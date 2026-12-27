//! Range extension thunks for long branches. As in the Mach-O linker,
//! place code in file order, looking ahead as far as a branch can reach.
//! An unplaced destination might be too far away, so reserve an entry
//! for it. When applying relocations we still branch directly if we can.

use hashbrown::HashMap;
use mold_common::layout::Group;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::output_section::{Member, Piece, add, align_to, layout_group, place_members};
use crate::context::Context;
use crate::input_files::FileId;
use crate::input_sections::SectionId;
use crate::symbol::{Origin, SymbolId};

const BATCH_SIZE: u32 = 10 << 20;
const MAX_THUNK_SIZE: u32 = 1 << 20;
const THUNK_ALIGN: u32 = 16;
// Each batch advances layout by a small fraction of the section.
const GROUP_SIZE: usize = 512;

// A local symbol has no SymbolId. Identify ordinary destinations by
// their defining section and offset, including the branch addend.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Destination {
    Section(SectionId, u32),
    Import(SymbolId, u32),
}

impl Destination {
    fn new<E: Target>(ctx: &Context<E>, file: FileId, raw: u32, addend: i32) -> Option<Self> {
        let obj = &ctx.files[file.index()];
        let id = obj.symbols[raw as usize];
        let origin = if id.is_global() {
            let id = ctx.canonical(id);
            let origin = ctx.symbols[id].origin;
            if matches!(origin, Origin::Import(_, true)) {
                return Some(Self::Import(id, addend as u32));
            }
            origin
        } else {
            obj.local_origin(file, raw)
        };
        let Origin::Section(id, offset) = origin else { return None };
        let id = ctx.section(id).replacement().unwrap_or(id);
        Some(Self::Section(id, offset.wrapping_add_signed(addend)))
    }

    fn rva<E: Target>(self, ctx: &Context<E>) -> Option<u32> {
        let (addr, offset) = match self {
            Self::Section(id, off) => (ctx.section(id).assigned_addr()?, off),
            Self::Import(id, off) => (ctx.symbols[id].addr?, off),
        };
        Some(addr.rva.wrapping_add(offset))
    }
}

#[derive(Default)]
pub(crate) struct Pending {
    entries: Vec<(Destination, u32)>,
    end: u32,
}

pub(crate) struct Entry {
    pub target: u32,
    pub offset: u32,
}

impl Pending {
    pub fn end(&self) -> u32 {
        self.end
    }

    pub fn resolve<E: Target>(self, ctx: &Context<E>) -> Vec<Entry> {
        let mut entries: Vec<_> = self
            .entries
            .into_iter()
            .filter_map(|(dest, offset)| Some(Entry { target: dest.rva(ctx)?, offset }))
            .collect();
        entries.par_sort_unstable_by_key(|e| (e.target, e.offset));
        entries
    }

    pub fn layout<E: Target>(
        &mut self,
        ctx: &mut Context<E>,
        base: Address,
        members: &mut [Member],
        last_code: bool,
    ) -> u32 {
        let _t = ctx.timer("create_range_extension_thunks");
        let mut offset = 0;
        let mut latest = HashMap::new();
        let n = members.len();
        // /merge can put tables or BSS in the code section. Never
        // insert a thunk in the middle of such a range.
        for run in members.chunk_by_mut(|a, b| a.code == b.code) {
            let mut layout = Layout {
                groups: run.par_chunks(GROUP_SIZE).map(layout_group).collect(),
                offset,
                placed: 0,
            };
            if !run[0].code {
                layout.place(ctx, base, run, 0, u32::MAX);
                offset = layout.offset;
                continue;
            }

            // [b, c) is the batch whose branches we examine. d is the
            // first member we haven't placed. Put new entries there, as
            // far from b as possible, leaving room for the thunk itself.
            let mut b = 0;
            while b < run.len() {
                let start = if b == layout.placed {
                    align_to(layout.offset, run[b].alignment())
                } else {
                    run[b].offset
                };
                let limit =
                    start.saturating_add(E::BRANCH_RANGE - MAX_THUNK_SIZE) & !(THUNK_ALIGN - 1);
                layout.place(ctx, base, run, b, limit);
                let d = layout.placed;
                if b == 0 && d == n && last_code && add(base.rva, layout.offset) <= E::BRANCH_RANGE
                {
                    return layout.offset;
                }
                let batch_end = start.saturating_add(BATCH_SIZE);
                let c = b + 1 + run[b + 1..d].partition_point(|m| m.offset + m.size < batch_end);
                let end = run[c - 1].offset + run[c - 1].size;
                let first = end.saturating_sub(E::BRANCH_RANGE);
                for dest in scan_batch(ctx, base.rva, &run[b..c]) {
                    if latest.get(&dest).is_some_and(|&off| off >= first) {
                        continue;
                    }
                    if self.end != layout.offset {
                        layout.offset = align_to(layout.offset, THUNK_ALIGN);
                    }
                    latest.insert(dest, layout.offset);
                    self.entries.push((dest, layout.offset));
                    layout.offset = add(layout.offset, E::THUNK_SIZE);
                    self.end = layout.offset;
                }
                b = c;
            }
            offset = layout.offset;
        }
        offset
    }
}

// Lay out whole groups in parallel. At either end of the range we
// may have to stop partway through a group.
struct Layout {
    groups: Vec<Group>,
    placed: usize,
    offset: u32,
}

impl Layout {
    fn place<E: Target>(
        &mut self,
        ctx: &mut Context<E>,
        base: Address,
        members: &mut [Member],
        b: usize,
        limit: u32,
    ) {
        let mut d = self.placed;
        let mut offset = self.offset;
        let mut work = Vec::new();
        let mut rest = &mut members[d..];
        while !rest.is_empty() {
            let count = rest.len().min(GROUP_SIZE - d % GROUP_SIZE);
            let start = offset;
            let mut len = 0;
            if d.is_multiple_of(GROUP_SIZE)
                && self.groups[d / GROUP_SIZE].end(u64::from(offset)) <= u64::from(limit)
            {
                offset = self.groups[d / GROUP_SIZE].end(u64::from(offset)) as u32;
                len = count;
            } else {
                for m in &rest[..count] {
                    let end = add(align_to(offset, m.alignment()), m.size);
                    if end > limit && d + len != b {
                        break;
                    }
                    offset = end;
                    len += 1;
                }
            }
            if len == 0 {
                break;
            }
            work.push((rest.split_off_mut(..len).unwrap(), start));
            d += len;
            if len < count {
                break;
            }
        }
        let parts: Vec<_> =
            work.into_par_iter().map(|(m, off)| place_members(ctx, base, m, off).1).collect();
        for part in parts {
            part.record(ctx);
        }
        self.offset = offset;
        self.placed = d;
    }
}

fn scan_batch<E: Target>(ctx: &Context<E>, base: u32, batch: &[Member]) -> Vec<Destination> {
    batch
        .par_iter()
        .with_min_len(128)
        .filter_map(|m| {
            let Piece::Input(id) = m.piece else { return None };
            Some((id, base + m.offset))
        })
        .flat_map_iter(|(id, addr)| {
            let sec = ctx.section(id);
            let file = &ctx.files[id.file.index()];
            let data = sec.data(file);
            sec.relocs(file).iter().filter_map(move |rel| {
                let off = rel.offset.get();
                let addend = E::branch_addend(rel.ty.get(), data, off)?;
                let dest = Destination::new(ctx, id.file, rel.symbol.get(), addend)?;
                let pc = i64::from(addr + off);
                let range = i64::from(E::BRANCH_RANGE);
                if dest.rva(ctx).is_some_and(|rva| (-range..range).contains(&(i64::from(rva) - pc)))
                {
                    return None;
                }
                Some(dest)
            })
        })
        .collect()
}

// Entries for a given destination are sorted by offset. Look up
// the first one within reach, only when a direct branch overflows.
pub(crate) fn find<E: Target>(ctx: &Context<E>, place: Address, target: i64) -> Option<u32> {
    let out = ctx.output_sections.get(usize::from(place.section.checked_sub(1)?))?;
    let target = u32::try_from(target).ok()?;
    let first = place.offset.saturating_sub(E::BRANCH_RANGE);
    let i = out.thunks.partition_point(|e| (e.target, e.offset) < (target, first));
    let entry = out.thunks.get(i)?;
    (entry.target == target).then(|| out.hdr.virtual_address.get() + entry.offset)
}
