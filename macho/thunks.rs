//! This file creates range extension thunks, as mold's ELF linker does for
//! arm64 and other RISC targets. An arm64 branch instruction (b or bl)
//! reaches only 128 MiB forward or backward, so when the code is larger
//! than that, a branch to a function out of reach goes through a thunk: a
//! small piece of code placed among the functions that jumps anywhere
//! within 4 GiB (with adrp, add and br). x86-64 needs no thunks, as its
//! branches reach 2 GiB. (The macOS linker calls thunks "branch islands".)
//!
//! We lay out sections in file order, putting __text last among the
//! code sections of its segment. That way we know the addresses of the
//! stubs and other code that __text calls.
//!
//! Within a section we process the code in batches of 10 MiB. The
//! thunk for a batch goes at the farthest point from the batch's start
//! where every branch in the batch can still reach it. By then we know
//! the addresses of all functions up to that point, so we can check the
//! displacement of each branch to them. We assume a target we haven't
//! placed yet is out of reach.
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
use crate::chunks::{ChunkHeader, ChunkId, OutputSection, OutputSectionId};
use crate::context::Context;
use crate::input_sections::{InputSectionId, UNPLACED};
use crate::symbol::SymbolId;

/// We create a thunk for each 10 MiB batch of code (mold: 32 MiB).
const BATCH_SIZE: u64 = 10 << 20;

/// We assume that a single thunk is smaller than 1 MiB (mold: 16 MiB).
const MAX_THUNK_SIZE: u64 = 1 << 20;

const THUNK_ALIGN: u64 = 16;

/// A range-extension thunk: a block of jump entries placed inside an
/// output section so that branches whose targets are further than the
/// instruction's reach can hop through it.
#[derive(Debug)]
pub struct Thunk {
    /// Offset of the thunk within the output section.
    pub offset: u64,
    pub syms: Vec<SymbolId>,
}

/// Lays out one code section with range-extension thunks, as mold's
/// create_range_extension_thunks does. The current batch is [B, C).
/// D is the first member not yet placed. The thunk goes there, as
/// far as possible from B while staying in reach.
pub fn create_range_extension_thunks<E: Target>(ctx: &mut Context<E>, id: OutputSectionId) -> u64 {
    let _t = ctx.timer("create_range_extension_thunks");
    // A single batch advances D by much less than a whole section,
    // so use smaller groups here than in the ordinary layout.
    const GROUP_SIZE: usize = 512;
    let osec = ctx.output_section(id);
    let members = &osec.members;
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
    let (mut b, mut d) = (0, 0);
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

        // In most links the first batch places the entire section and
        // every possible target is in reach. Skip the relocation scan.
        if b == 0 && d == n && can_reach_all_code(ctx, id, offset) {
            break;
        }
        let c = batch_end(ctx, members, b, d);

        // Keep a thunk as long as the whole batch can reach it.
        let last = &ctx.isecs[members[c - 1]];
        let end = last.offset() as u64 + last.size as u64;
        while t < thunks.len() && thunks[t].offset + distance < end {
            for &sym in &thunks[t].syms {
                ctx.symbols[sym].unmark();
            }
            t += 1;
        }

        // Create a thunk for the batch and place it at D.
        let syms = scan_batch(ctx, &osec.hdr, &members[b..c]);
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

    ctx.output_section_mut(id).thunks = thunks;
    offset
}

/// Can every branch in this section reach all code, including stubs?
/// A later section has no address yet.
fn can_reach_all_code<E: Target>(ctx: &Context<E>, id: OutputSectionId, size: u64) -> bool {
    let from = &ctx.output_section(id).hdr;
    let distance = E::BRANCH_RANGE / 2;
    if size > distance {
        return false;
    }
    ctx.chunks.iter().all(|&chunk| {
        let to = ctx.chunk_header(chunk);
        chunk == ChunkId::Output(id)
            || !to.is_code()
            || (to.sect_idx < from.sect_idx
                && (from.addr + size).saturating_sub(to.addr) <= distance
                && (to.addr + to.size).saturating_sub(from.addr) <= distance)
    })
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

/// Scans `batch`'s branch relocations in parallel and returns the
/// symbols that need an entry in the batch's thunk: those whose target
/// may be out of reach and that no thunk still within reach covers (a
/// symbol claims its entry with mark()). A thunk entry jumps to its
/// symbol, so a branch with an addend never gets one; applying it
/// reports it if it is out of reach.
fn scan_batch<E: Target>(
    ctx: &Context<E>,
    hdr: &ChunkHeader,
    batch: &[InputSectionId],
) -> Vec<SymbolId> {
    // Collect candidates in branch order. Earlier thunks have already
    // marked the targets they cover. Deduplicate this batch after the
    // scan, so the first branch wins regardless of which worker saw it.
    let mut syms: Vec<_> = batch
        .par_iter()
        .with_min_len(128)
        .flat_map_iter(|&id| {
            let isec = &ctx.isecs[id];
            let file = &ctx.objs[isec.file as usize];
            let addr = hdr.addr + isec.offset() as u64;
            isec.rels(file).iter().filter_map(move |rel| {
                if !rel.is_func_call::<E>() || rel.addend(file) != 0 {
                    return None;
                }
                let sym = rel.sym(file)?;
                let p = addr + rel.offset as u64;
                (!ctx.symbols[sym].is_marked() && requires_thunk(ctx, hdr, p, sym)).then_some(sym)
            })
        })
        .collect();
    syms.retain(|&id| ctx.symbols[id].mark());
    syms
}

/// Test the actual branch displacement unless the target still has
/// to be placed, in this section or in a later one.
fn requires_thunk<E: Target>(ctx: &Context<E>, from: &ChunkHeader, pc: u64, id: SymbolId) -> bool {
    let sym = &ctx.symbols[id];
    let Some((chunk, addr)) = sym.branch_target(ctx) else {
        // A DTrace probe (no defining file) won't be a branch in the output.
        return sym.file().is_some();
    };
    if ctx.chunk_header(chunk).sect_idx > from.sect_idx {
        return true;
    }
    let distance = (E::BRANCH_RANGE / 2) as i64;
    !(-distance..distance).contains(&(addr.wrapping_sub(pc) as i64))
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
