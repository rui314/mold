//! This file creates range extension thunks, as mold's ELF linker does for
//! arm64 and other RISC targets. An arm64 branch instruction (b or bl)
//! reaches only 128 MiB forward or backward, so when the code is larger
//! than that, a branch to a function out of reach goes through a thunk: a
//! small piece of code placed among the functions that jumps anywhere
//! within 4 GiB (with adrp, add and br). x86-64 needs no thunks, as its
//! branches reach 2 GiB. (The macOS linker calls thunks "branch islands".)
//!
//! Most programs are small enough to need no thunks, and the macOS linker
//! creates them only for branches that are really out of reach. So first,
//! need_thunks bounds the span of the code, from the start of the first
//! code section to the end of the last, __stubs and __objc_stubs included.
//! If it fits within a branch's reach, the code is laid out without
//! thunks.
//!
//! Otherwise, each code section is laid out with thunks as mold does it.
//! The code is processed in batches of 10 MiB, and the thunk for a batch is
//! placed at the farthest point from the batch's start where every branch
//! in the batch can still reach it. When a batch's branches are examined,
//! every function up to that point already has its final address, so a
//! branch to one of them gets a thunk entry only if it really is out of
//! reach, and a function beyond that point is assumed to be. Branches to
//! other code sections and to the stubs are judged by bounds on how far
//! away those can be.
//!
//! As in mold, a thunk entry belongs to a symbol, not to a branch: one
//! entry serves all branches to the same symbol from the batches within
//! its reach, and gather_thunk_addresses records each symbol's entries so
//! that an out-of-range branch picks one it can reach. mold also removes
//! the entries that turn out to be unneeded once all addresses are final,
//! and lays the section out again. We don't, because examining every
//! branch again and placing __TEXT a second time (which re-encodes
//! __unwind_info) cost 5% of a debug build of clang's link time. The extra
//! entries are just unused code.

use mold_common::bits::align_to;
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::output_section::{layout_group, place_members};
use crate::chunks::{ChunkId, OutputSection, OutputSectionId};
use crate::context::Context;
use crate::input_files::FileId;
use crate::input_sections::InputSectionId;
use crate::macho::{S_ATTR_PURE_INSTRUCTIONS, S_ATTR_SOME_INSTRUCTIONS};
use crate::symbol::SymbolId;

/// We create a thunk for each 10 MiB batch of code (mold: 32 MiB).
const BATCH_SIZE: u64 = 10 << 20;

/// We assume that a single thunk is smaller than 1 MiB (mold: 16 MiB).
const MAX_THUNK_SIZE: u64 = 1 << 20;

const THUNK_ALIGN: u64 = 16;

/// A subsection offset that hasn't been assigned yet.
const UNPLACED: u32 = u32::MAX;

/// A range-extension thunk: a block of jump entries placed inside an
/// output section so that branches whose targets are further than the
/// instruction's reach can hop through it.
#[derive(Debug)]
pub struct Thunk {
    /// Offset of the thunk within the output section.
    pub offset: u64,
    pub syms: Vec<SymbolId>,
}

/// Whether the link needs range-extension thunks: Some(false) if its
/// code spans no more than a branch reaches, Some(true) if it may span
/// more, and None if only the placement can tell - the span then holds
/// a chunk sized as it is placed (a shared-region image's __stubs come
/// after __unwind_info) or crosses segments. With -no_branch_islands it
/// gets none: a branch out of reach is then a fixup error.
pub fn need_thunks<E: Target>(ctx: &Context<E>) -> Option<bool> {
    if E::THUNK_SIZE == 0 || ctx.args.no_branch_islands {
        return Some(false);
    }
    let Some((first, last)) = code_range(ctx) else {
        return Some(false);
    };
    let segname = ctx.chunk_header(ctx.chunks[first]).segname;
    let span = ctx.chunks[first..=last]
        .iter()
        .map(|&id| chunk_room(ctx, id, segname, false))
        .sum::<Option<u64>>()?;
    Some(span > E::BRANCH_RANGE / 2)
}

/// The span of the placed code: from the start of the first code chunk
/// to the end of the last.
pub fn code_span<E: Target>(ctx: &Context<E>) -> u64 {
    let (lo, hi) = ctx
        .chunks
        .iter()
        .filter(|&&id| is_code(ctx, id))
        .map(|&id| ctx.chunk_header(id))
        .fold((u64::MAX, 0), |(lo, hi), hdr| (lo.min(hdr.addr), hi.max(hdr.addr + hdr.size)));
    hi.saturating_sub(lo)
}

/// Lays out every code section with range-extension thunks, in output
/// order, so that the sections before the one being laid out have
/// their final sizes.
pub fn create_range_extension_thunks<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("create_range_extension_thunks");
    let Some((first, last)) = code_range(ctx) else {
        return;
    };
    for pos in first..=last {
        if let ChunkId::Output(id) = ctx.chunks[pos]
            && is_code(ctx, ctx.chunks[pos])
        {
            let mut reach = Reach::new(ctx, id, first, pos, last);
            create_thunks(ctx, &mut reach);
        }
    }
}

/// Whether a chunk is code, which gets thunks: a non-empty executable
/// section, in whatever segment.
fn is_code<E: Target>(ctx: &Context<E>, id: ChunkId) -> bool {
    let hdr = ctx.chunk_header(id);
    hdr.flags & (S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS) != 0 && hdr.size > 0
}

/// The positions in the output order of the first and the last code
/// chunk.
fn code_range<E: Target>(ctx: &Context<E>) -> Option<(usize, usize)> {
    let first = ctx.chunks.iter().position(|&id| is_code(ctx, id))?;
    let last = ctx.chunks.iter().rposition(|&id| is_code(ctx, id))?;
    Some((first, last))
}

/// An upper bound on the room a chunk takes in the code span: its size
/// and the padding its alignment may put before it, plus, for a code
/// section still to get its thunks (`grows`), those thunks. None for a
/// chunk outside `segname`, which the segments' placement may put
/// anywhere, or one whose size is only known once it is placed.
fn chunk_room<E: Target>(
    ctx: &Context<E>,
    id: ChunkId,
    segname: &[u8],
    grows: bool,
) -> Option<u64> {
    let hdr = ctx.chunk_header(id);
    if hdr.segname != segname || matches!(id, ChunkId::MachHeader | ChunkId::UnwindInfo) {
        return None;
    }
    let align = 1 << hdr.p2align;
    let mut room = hdr.size + align - 1;
    if let ChunkId::Output(osec) = id
        && grows
        && is_code(ctx, id)
    {
        // Every two batches cover at least BATCH_SIZE bytes, and each
        // thunk may shift the member after it to a new alignment.
        let members = ctx.output_section(osec).members.len() as u64;
        let thunks = members.min(2 * hdr.size.div_ceil(BATCH_SIZE) + 1);
        room += thunks * (MAX_THUNK_SIZE + THUNK_ALIGN + align);
    }
    Some(room)
}

/// Where a code chunk lies relative to the section being laid out:
/// within the code span before or after it, or outside the span.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Before,
    After,
    Outside,
}

/// What a branch from the code section being laid out can reach.
struct Reach {
    osec: OutputSectionId,
    /// The side of each output section, and of the stubs.
    sides: Vec<Side>,
    stubs: Side,
    objc_stubs: Side,
    /// Upper bounds on the room the code span takes before the section
    /// and after it, if known.
    before: Option<u64>,
    after: Option<u64>,
    /// Whether all of the code before the current batch's end, and all
    /// of it after the batch's start, is within reach of the batch.
    backward: bool,
    forward: bool,
}

impl Reach {
    fn new<E: Target>(
        ctx: &Context<E>,
        osec: OutputSectionId,
        first: usize,
        pos: usize,
        last: usize,
    ) -> Self {
        // The span is the code of the section's own segment: the
        // segments' placement may put another's code anywhere.
        let hdr = ctx.chunk_header(ctx.chunks[pos]);
        let in_span = |i: &usize| {
            let id = ctx.chunks[*i];
            is_code(ctx, id) && ctx.chunk_header(id).segname == hdr.segname
        };
        let first = (first..=pos).find(in_span).unwrap();
        let last = (pos..=last).rev().find(in_span).unwrap();

        let side = |i: usize| match i {
            _ if i < first || last < i => Side::Outside,
            _ if i < pos => Side::Before,
            _ => Side::After,
        };
        let mut sides = vec![Side::Outside; ctx.output_sections.len()];
        let (mut stubs, mut objc_stubs) = (Side::Outside, Side::Outside);
        for (i, &id) in ctx.chunks.iter().enumerate() {
            match id {
                ChunkId::Output(id) => sides[id.index()] = side(i),
                ChunkId::Stubs => stubs = side(i),
                ChunkId::ObjcStubs => objc_stubs = side(i),
                _ => {}
            }
        }

        let room = |ids: &[ChunkId], grows| {
            ids.iter().map(|&id| chunk_room(ctx, id, hdr.segname, grows)).sum::<Option<u64>>()
        };
        let before = room(&ctx.chunks[first..pos], false).map(|room| room + (1 << hdr.p2align) - 1);
        let after = room(&ctx.chunks[pos + 1..=last], true);
        Self { osec, sides, stubs, objc_stubs, before, after, backward: false, forward: false }
    }
}

/// Lays out one code section with range-extension thunks, as mold's
/// create_range_extension_thunks does. The layout proceeds with four
/// member indices that only move forward, A <= B <= C <= D: [B, C) is
/// the current batch, D the first member not yet placed - the thunk
/// for the batch goes there, the farthest a thunk stays within reach
/// of B - and A the first member within reach of C, before which
/// thunks are out of the batch's reach.
fn create_thunks<E: Target>(ctx: &mut Context<E>, reach: &mut Reach) {
    // A single batch advances D by much less than a whole section,
    // so use smaller groups here than in the initial layout.
    const GROUP_SIZE: usize = 512;
    let id = reach.osec;
    let members = &ctx.output_sections[id.index()].members;
    let groups: Vec<_> = members
        .par_chunks(GROUP_SIZE)
        .map(|m| {
            for &id in m {
                ctx.isecs[id].set_offset(UNPLACED);
            }
            layout_group(&ctx.isecs, m)
        })
        .collect();
    let mut starts = Vec::new();

    let distance = E::BRANCH_RANGE / 2;
    let n = members.len();
    let mut thunks: Vec<Thunk> = Vec::new();
    let (mut a, mut b, mut d) = (0, 0, 0);
    let mut offset = 0;
    // The first thunk still within reach of the current batch.
    let mut t = 0;

    while b < n {
        // Move D forward as far as a thunk there stays within reach
        // of B. Place B itself immediately so we know its offset. Skip
        // whole groups that fit and lay them out in parallel before
        // examining the branches, handling partial groups one member
        // at a time.
        let fits = |end| {
            align_to(end, THUNK_ALIGN) + MAX_THUNK_SIZE
                <= ctx.isecs[members[b]].offset() as u64 + distance
        };
        while d < n {
            if b != d && d.is_multiple_of(GROUP_SIZE) {
                let end = groups[d / GROUP_SIZE].end(offset);
                if fits(end) {
                    let next = (d + GROUP_SIZE).min(n);
                    starts.push((&members[d..next], offset));
                    offset = end;
                    d = next;
                    continue;
                }
            }
            let isec = &ctx.isecs[members[d]];
            let start = isec.align_offset(offset);
            let end = start + isec.size as u64;
            if b != d && !fits(end) {
                break;
            }
            isec.set_offset(start as u32);
            offset = end;
            d += 1;
        }
        starts.par_iter().for_each(|&(m, start)| {
            place_members(&ctx.isecs, m, start);
        });
        starts.clear();

        let c = batch_end(ctx, members, b, d);

        // Unmark the symbols of the thunks out of reach of C, so that
        // they can take new entries.
        let c_offset = if c == d { offset } else { ctx.isecs[members[c]].offset() as u64 };
        a += members[a..b].partition_point(|&m| {
            (ctx.isecs[m].offset() as u64) < c_offset.saturating_sub(distance)
        });
        while t < thunks.len() && thunks[t].offset < ctx.isecs[members[a]].offset() as u64 {
            for &sym in &thunks[t].syms {
                ctx.symbols[sym].unmark();
            }
            t += 1;
        }

        // The code after the section is within reach of the batch if
        // the section's end is known closely enough: once all of it is
        // placed, only the thunks of the batches left, this one's
        // included, still go in, at its end.
        let b_offset = ctx.isecs[members[b]].offset() as u64;
        reach.backward = reach.before.is_some_and(|before| before + c_offset <= distance);
        reach.forward = d == n
            && reach.after.is_some_and(|after| {
                let batches = batches_left(ctx, members, b);
                offset + batches * (MAX_THUNK_SIZE + THUNK_ALIGN) + after - b_offset <= distance
            });

        // Create a thunk for the batch and place it at D.
        let syms = scan_batch(ctx, &members[b..c], reach);
        if !syms.is_empty() {
            offset = align_to(offset, THUNK_ALIGN);
            let size = syms.len() as u64 * E::THUNK_SIZE;
            debug_assert!(size <= MAX_THUNK_SIZE);
            thunks.push(Thunk { offset, syms });
            offset += size;
        }
        b = c;
    }

    // Marks of the thunks still in reach at the end are cleared too.
    for thunk in &thunks[t..] {
        for &sym in &thunk.syms {
            ctx.symbols[sym].unmark();
        }
    }

    // Entry order only matters when assigning addresses. Sort the
    // symbols of all thunks in parallel for deterministic output.
    thunks.par_iter_mut().for_each(|t| t.syms.sort_unstable());
    let osec = &mut ctx.output_sections[id.index()];
    osec.hdr.size = offset;
    osec.thunks = thunks;
}

/// The end of the batch that starts at member `b`: it takes the members
/// that end within BATCH_SIZE bytes of it, one at least, and none at D
/// or beyond.
fn batch_end<E: Target>(ctx: &Context<E>, members: &[InputSectionId], b: usize, d: usize) -> usize {
    let limit = ctx.isecs[members[b]].offset() as u64 + BATCH_SIZE;
    b + 1
        + members[b + 1..d].partition_point(|&m| {
            let isec = &ctx.isecs[m];
            (isec.offset() as u64 + isec.size as u64) < limit
        })
}

/// The number of batches from member `b` to the end of a section whose
/// members are all placed.
fn batches_left<E: Target>(ctx: &Context<E>, members: &[InputSectionId], b: usize) -> u64 {
    let mut batches = 0;
    let mut i = b;
    while i < members.len() {
        i = batch_end(ctx, members, i, members.len());
        batches += 1;
    }
    batches
}

/// Scans `batch`'s branch relocations in parallel and returns the
/// symbols that need an entry in the batch's thunk: those whose target
/// may be out of reach and that no thunk still within reach covers (a
/// symbol claims its entry with mark()). A thunk entry jumps to its
/// symbol, so a branch with an addend never gets one; applying it
/// reports it if it is out of reach. mold scans each batch's members
/// with par_iter and dedups with the symbol's atomic mark the same way.
fn scan_batch<E: Target>(
    ctx: &Context<E>,
    batch: &[InputSectionId],
    reach: &Reach,
) -> Vec<SymbolId> {
    // Each batch has its own parallel scan. Avoid splitting it into
    // many tiny jobs on machines with a large number of workers.
    batch
        .par_iter()
        .with_min_len(128)
        .fold(Vec::new, |mut syms, &id| {
            let isec = &ctx.isecs[id];
            let file = &ctx.objs[isec.file as usize];
            let offset = isec.offset() as u64;
            for rel in isec.rels(file) {
                if !rel.is_func_call::<E>() || rel.addend != 0 {
                    continue;
                }
                let Some(sym) = rel.sym(file) else {
                    continue;
                };
                let p = offset + rel.offset as u64;
                if requires_thunk(ctx, reach, p, sym) && ctx.symbols[sym].mark() {
                    syms.push(sym);
                }
            }
            syms
        })
        .reduce(Vec::new, |mut syms, mut other| {
            syms.append(&mut other);
            syms
        })
}

/// Whether a branch at offset `p` of the section being laid out may not
/// reach `sym`, where it goes: its subsection, its stub (an import or a
/// weak definition that may be interposed) or its _objc_msgSend stub.
fn requires_thunk<E: Target>(ctx: &Context<E>, reach: &Reach, p: u64, id: SymbolId) -> bool {
    let sym = &ctx.symbols[id];
    let stub = sym.stub_idx(&ctx.symbols).is_some();
    let side = match sym.file() {
        _ if stub && sym.is_interposable(ctx) => reach.stubs,
        Some(FileId::Dylib(_)) if stub => reach.stubs,
        Some(FileId::Obj(_)) => match sym.input_section() {
            Some(target) => {
                let target = &ctx.isecs[ctx.isecs.resolve(target as usize)];
                match target.output_section() {
                    Some(ChunkId::Output(osec)) if osec == reach.osec => {
                        let offset = target.offset();
                        if offset == UNPLACED {
                            Side::After
                        } else {
                            let distance = (E::BRANCH_RANGE / 2) as i64;
                            let t = offset as u64 + sym.value;
                            return !(-distance..distance).contains(&(t.wrapping_sub(p) as i64));
                        }
                    }
                    Some(ChunkId::Output(osec)) => reach.sides[osec.index()],
                    _ => Side::Outside,
                }
            }
            None if sym.objc_stub_idx(&ctx.symbols).is_some() => reach.objc_stubs,
            None => Side::Outside,
        },
        // A DTrace symbol, at address 0: a probe site needs no thunk,
        // being no branch in the output (see dtrace).
        None => return false,
        _ => Side::Outside,
    };
    match side {
        Side::Before => !reach.backward,
        Side::After => !reach.forward,
        Side::Outside => true,
    }
}

/// Records every thunk entry's address on its symbol (SymbolAux::
/// thunk_addrs), in address order, so that applying an out-of-range
/// branch can pick the entry within reach. mold's
/// gather_thunk_addresses.
pub fn gather_thunk_addresses<E: Target>(ctx: &mut Context<E>) {
    // The sections are read while the symbols' aux data is written, so
    // the borrows are split.
    let chunks = &ctx.chunks;
    let output_sections = &ctx.output_sections;
    let symbols = &mut ctx.symbols;
    for &id in chunks {
        let ChunkId::Output(id) = id else { continue };
        let osec = &output_sections[id.index()];
        let base = osec.hdr.addr;
        for thunk in &osec.thunks {
            for (i, &sym) in thunk.syms.iter().enumerate() {
                let addr = base + thunk.offset + i as u64 * E::THUNK_SIZE;
                symbols.aux_mut(sym).thunk_addrs.push(addr);
            }
        }
    }
}

/// Writes an output section's range-extension thunks, between its
/// members, to `buf`, its contents.
pub fn copy_buf<E: Target>(ctx: &Context<E>, osec: &OutputSection, buf: &mut [u8]) {
    for thunk in &osec.thunks {
        let off = thunk.offset as usize;
        let end = off + thunk.syms.len() * E::THUNK_SIZE as usize;
        E::write_thunk(ctx, osec.hdr.addr + thunk.offset, &thunk.syms, &mut buf[off..end]);
    }
}
