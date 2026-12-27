//! Groups input sections by PE name. In particular, .CRT$XCA, .CRT$XCU
//! and .CRT$XCZ are three ordered contributions to a single .CRT, even
//! when a /merge option puts the entire list in .rdata.

use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::fatal;
use mold_common::layout::{GROUP_SIZE, Group, group_offsets};
use mold_common::parallel::{extend_batches, for_each_range_mut};
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::guard::GuardTables;
use crate::chunks::headers::header_size;
use crate::chunks::{self, ChunkId, Location, debug, reloc};
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::input_sections::SectionId;
use crate::thunks;

pub const CODE: u32 = IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_EXECUTE;
pub const RDATA: u32 = IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ;
pub const DATA: u32 = RDATA | IMAGE_SCN_MEM_WRITE;
const CONTENTS: u32 =
    IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_CNT_UNINITIALIZED_DATA;
const ATTRS: u32 = IMAGE_SCN_MEM_READ
    | IMAGE_SCN_MEM_WRITE
    | IMAGE_SCN_MEM_EXECUTE
    | IMAGE_SCN_MEM_DISCARDABLE
    | IMAGE_SCN_MEM_SHARED
    | IMAGE_SCN_MEM_NOT_CACHED
    | IMAGE_SCN_MEM_NOT_PAGED;
pub(crate) const OUTPUT_FLAGS: u32 = CONTENTS | ATTRS;

#[derive(Clone, Copy, Debug)]
pub enum Piece {
    Input(SectionId),
    Synthetic(ChunkId),
}

pub struct Member {
    pub piece: Piece,
    pub offset: u32,
    pub size: u32,
    p2align: u8,
    pub(crate) code: bool,
    uninitialized: bool,
    pdata: bool,
}

impl Member {
    pub(crate) fn alignment(&self) -> u32 {
        1 << self.p2align
    }
}

pub struct OutputSection {
    pub name: Vec<u8>,
    pub hdr: SectionHeader,
    pub members: Vec<Member>,
    pub(crate) thunks: Vec<thunks::Entry>,
}

#[cold]
fn too_large() -> ! {
    fatal!("PE image exceeds 4 GiB");
}

pub fn add(a: u32, b: u32) -> u32 {
    a.checked_add(b).unwrap_or_else(|| too_large())
}

pub(crate) fn align_to(val: u32, align: u32) -> u32 {
    val.checked_next_multiple_of(align).unwrap_or_else(|| too_large())
}

pub(crate) fn name_without_suffix(name: &[u8]) -> &[u8] {
    name.split(|&c| c == b'$').next().unwrap()
}

// GCC uses both .text$foo and .text.foo. In particular, all .pdata
// contributions must end up in one sorted exception directory.
fn section_base<'a>(args: &Args, name: &'a [u8]) -> &'a [u8] {
    let name = name_without_suffix(name);
    if args.mingw
        && name.starts_with(b".")
        && let Some(i) = name[1..].iter().position(|&c| c == b'.')
        && matches!(
            &name[..i + 1],
            b".text"
                | b".rdata"
                | b".data"
                | b".bss"
                | b".pdata"
                | b".xdata"
                | b".ctors"
                | b".dtors"
        )
    {
        return &name[..i + 1];
    }
    name
}

pub(crate) fn output_name<'a>(args: &'a Args, original: &'a [u8]) -> &'a [u8] {
    let mut name = section_base(args, original);
    // An acyclic chain can use each explicit /merge at most once.
    // Implicit merges may occur at several points along the chain.
    let mut remaining = args.directives.merges.len();
    loop {
        if let Some(dest) = args.directives.merges.get(name) {
            if remaining == 0 {
                fatal!("cycle in /merge directives for {}", display(original));
            }
            remaining -= 1;
            name = dest;
            continue;
        }
        name = match name {
            b".xdata" | b".CRT" | b".idata" | b".didat" | b".edata" | b".00cfg" => b".rdata",
            b".ctors" | b".dtors" if args.mingw => b".rdata",
            b".bss" => b".data",
            _ => return name,
        };
    }
}

// Place .text last among code sections so that branches from .text
// can use the addresses of code in other sections.
fn order(out: &OutputSection) -> u8 {
    match out.name.as_slice() {
        b".reloc" => 8,
        name if name.starts_with(b".debug_") => 9,
        b".text" => 1,
        _ if out.hdr.characteristics.get() & IMAGE_SCN_CNT_CODE != 0 => 0,
        b".rdata" => 2,
        b".data" => 3,
        b".pdata" => 4,
        b".tls" => 5,
        b".rsrc" => 7,
        _ => 6,
    }
}

impl OutputSection {
    pub fn new(name: &[u8]) -> Self {
        let mut hdr = SectionHeader::default();
        let n = name.len().min(8);
        hdr.name[..n].copy_from_slice(&name[..n]);
        Self { name: name.to_vec(), hdr, members: vec![], thunks: vec![] }
    }

    fn push(&mut self, piece: Piece, size: u32, align: u32, flags: u32) {
        let flags = flags & OUTPUT_FLAGS;
        self.hdr.characteristics.set(self.hdr.characteristics.get() | flags);
        let code = flags & IMAGE_SCN_CNT_CODE != 0;
        let uninitialized = flags & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0;
        let pdata = self.name == b".pdata";
        debug_assert!(align.is_power_of_two());
        let p2align = align.trailing_zeros() as u8;
        self.members.push(Member { piece, size, offset: 0, p2align, code, uninitialized, pdata });
    }

    fn layout<E: Target>(&mut self, ctx: &mut Context<E>, last_code: bool) -> thunks::Pending {
        // BSS must be at the end so the loader can zero-fill it.
        if self.hdr.characteristics.get() & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
            self.members.sort_by_key(|m| m.uninitialized);
        }
        let mut flags = self.hdr.characteristics.get();
        // Count a mixed section only once in the optional header.
        if flags & IMAGE_SCN_CNT_CODE != 0 {
            flags &= !(IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_CNT_UNINITIALIZED_DATA);
        } else if flags & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
            flags &= !IMAGE_SCN_CNT_UNINITIALIZED_DATA;
        }
        if let Some(attrs) = ctx.args.directives.section_flags.get(&self.name) {
            flags = (flags & CONTENTS) | attrs;
        }
        self.hdr.characteristics.set(flags);

        let base = Address {
            rva: ctx.image_size,
            section: ctx.output_sections.len() as u16 + 1,
            offset: 0,
        };
        self.hdr.virtual_address.set(base.rva);
        let mut pending = thunks::Pending::default();
        let size = if E::BRANCH_RANGE != 0 && flags & IMAGE_SCN_CNT_CODE != 0 {
            pending.layout(ctx, base, &mut self.members, last_code)
        } else {
            assign_offsets(ctx, base, &mut self.members)
        };
        // Keep an address for symbols in an otherwise empty section.
        self.hdr.virtual_size.set(size.max(1));
        let (members, _) = self.file_members();
        let end = members.last().map_or(0, |m| m.offset + m.size).max(pending.end());
        if end != 0 {
            self.hdr.data_offset.set(ctx.file_size);
            self.hdr.size.set(align_to(end, ctx.args.file_align));
            ctx.file_size = add(ctx.file_size, self.hdr.size.get());
        }
        ctx.image_size =
            align_to(add(base.rva, self.hdr.virtual_size.get()), ctx.args.section_align);
        pending
    }

    // Return the members with bytes in the file and the start of BSS,
    // if any. A trailing zero-length marker can be aligned past the
    // end of the file. It only needs a virtual address.
    fn file_members(&self) -> (&[Member], Option<u32>) {
        let n = self.members.partition_point(|m| !m.uninitialized);
        let (data, bss) = self.members.split_at(n);
        let len = data.iter().rposition(|m| m.size != 0).map_or(0, |i| i + 1);
        (&data[..len], bss.first().map(|m| m.offset))
    }

    pub fn write_to<E: Target>(&self, ctx: &Context<E>, buf: &mut [u8]) {
        let (members, bss) = self.file_members();
        // BSS may begin inside the file-aligned padding after code.
        // Those bytes must remain zero.
        let end = bss.map_or(buf.len(), |off| (off as usize).min(buf.len()));
        for_each_range_mut(
            members,
            &mut buf[..end],
            |m| m.offset as usize,
            |_, m, slice| {
                let (own, padding) = slice.split_at_mut(m.size as usize);
                if !own.is_empty() {
                    match m.piece {
                        Piece::Input(id) => ctx.section(id).write_to(ctx, id.file, own),
                        Piece::Synthetic(id) => chunks::copy_buf(ctx, id, own),
                    }
                }
                // /merge may put code and data in the same section.
                if m.code {
                    padding.fill(E::PADDING);
                }
            },
        );
        // The member padding above includes the space reserved for thunks.
        for thunk in &self.thunks {
            let off = thunk.offset;
            E::write_thunk(
                &mut buf[off as usize..],
                self.hdr.virtual_address.get() + off,
                thunk.target,
            );
        }
    }
}

// Each worker assigns input addresses directly. Only the synthetic
// chunks and the exception directory need to be collected in order.
#[derive(Default)]
pub(crate) struct Locations {
    chunks: Vec<(ChunkId, Location)>,
    pdata: Location,
}

impl Locations {
    pub(crate) fn record<E: Target>(self, ctx: &mut Context<E>) {
        ctx.pdata.append_pdata(self.pdata);
        for (id, loc) in self.chunks {
            *ctx.chunk_location_mut(id) = loc;
            // Direct calls can use the thunk addresses as soon as we
            // place the code, before the IAT has an address.
            match id {
                ChunkId::Thunks => ctx.imports.assign_thunks::<E>(&mut ctx.symbols, loc.addr),
                ChunkId::DelayThunks => {
                    ctx.delay_imports.assign_thunks::<E>(&mut ctx.symbols, loc.addr)
                }
                ChunkId::Imports => ctx.imports.assign_data(&mut ctx.symbols, loc.addr),
                ChunkId::DelayIat => ctx.delay_imports.assign_data(&mut ctx.symbols, loc.addr),
                ChunkId::LocalIat => {
                    for (i, &(id, _)) in ctx.local_imports.iter().enumerate() {
                        ctx.symbols[id].addr = Some(loc.addr.plus(i as u32 * 8));
                    }
                }
                _ => (),
            }
        }
    }
}

pub(crate) fn place_members<E: Target>(
    ctx: &Context<E>,
    base: Address,
    members: &mut [Member],
    mut offset: u32,
) -> (u32, Locations) {
    let mut part = Locations::default();
    for m in members {
        m.offset = align_to(offset, m.alignment());
        offset = add(m.offset, m.size);
        let addr = Address { rva: add(base.rva, m.offset), offset: m.offset, ..base };
        let loc = || Location { addr, file_offset: add(ctx.file_size, m.offset), size: m.size };
        match m.piece {
            Piece::Input(id) => ctx.section(id).set_addr(addr),
            Piece::Synthetic(id) => part.chunks.push((id, loc())),
        }
        if m.pdata {
            part.pdata.append_pdata(loc());
        }
    }
    (offset, part)
}

// Preserve the exact sequential layout even when a group boundary
// falls in the middle of a table such as .pdata.
pub(crate) fn layout_group(members: &[Member]) -> Group {
    let mut group = Group::default();
    for m in members {
        group.append(m.size as u64, m.alignment() as u64, 0);
    }
    group
}

fn assign_offsets<E: Target>(ctx: &mut Context<E>, base: Address, members: &mut [Member]) -> u32 {
    if members.len() <= GROUP_SIZE {
        let (size, part) = place_members(ctx, base, members, 0);
        part.record(ctx);
        return size;
    }

    let (starts, size) = group_offsets(members, layout_group);
    let size = u32::try_from(size).unwrap_or_else(|_| too_large());
    let parts: Vec<_> = members
        .par_chunks_mut(GROUP_SIZE)
        .zip(starts)
        .map(|(block, start)| place_members(ctx, base, block, start as u32).1)
        .collect();
    for part in parts {
        part.record(ctx);
    }
    size
}

// A large C++ link has millions of sections but few distinct names.
// Bin by full name so that only the bins need to be sorted. Iterate
// over the sections in a file sequentially so the same hash table
// can serve many small files in a single Rayon job.
fn bin_sections<E: Target>(ctx: &Context<E>) -> Vec<OutputSection> {
    let mut parts: Vec<_> = ctx
        .par_objects()
        .flat_map_iter(|(id, file)| {
            file.sections.iter().enumerate().map(move |(j, sec)| (SectionId::new(id, j), sec))
        })
        .filter(|(_, sec)| sec.is_output(&ctx.args))
        .fold(HashMap::new, |mut groups, (id, sec)| {
            let out = groups
                .entry(sec.name)
                .or_insert_with(|| OutputSection::new(section_base(&ctx.args, sec.name)));
            let flags = match out.name.as_slice() {
                b".CRT" | b".xdata" | b".pdata" | b".idata" | b".rsrc" => RDATA,
                // The TLS template is a single range ending at _tls_end.
                // Moving zero-filled fields to the BSS tail could put them
                // outside the template. Keep their bytes in the image.
                b".tls" => {
                    (sec.flags & !IMAGE_SCN_CNT_UNINITIALIZED_DATA) | IMAGE_SCN_CNT_INITIALIZED_DATA
                }
                _ => sec.flags,
            };
            // RUNTIME_FUNCTION records must be consecutive even if
            // an input requests stronger alignment.
            let align = if out.name == b".pdata" { 4 } else { sec.alignment() };
            out.push(Piece::Input(id), sec.size, align, flags);
            groups
        })
        .flatten_iter()
        .collect();

    // Add import thunks before concatenating the .text bins. Moving
    // them to the front afterwards would shift every input member.
    let mut text = OutputSection::new(b".text");
    for (id, size) in [
        (ChunkId::Thunks, ctx.imports.thunk_size::<E>()),
        (ChunkId::DelayThunks, ctx.delay_imports.thunk_size::<E>()),
    ] {
        if size != 0 {
            text.push(Piece::Synthetic(id), size, 16, CODE);
        }
    }
    if !text.members.is_empty() {
        parts.insert(0, (b".text", text));
    }

    // Rayon preserves input order and each map has only one bin per
    // full name. A stable sort therefore gives us the order of '$'
    // suffixes, with input order breaking ties.
    parts.par_sort_by_key(|p| p.0);
    let mut indices = HashMap::new();
    let mut sections = Vec::new();
    for (name, part) in parts {
        let base = section_base(&ctx.args, name);
        let index = *indices.entry(base).or_insert_with(|| {
            sections.push(Vec::new());
            sections.len() - 1
        });
        sections[index].push(part);
    }
    sections
        .into_par_iter()
        .map(|parts| {
            let mut iter = parts.into_iter();
            let mut out = iter.next().unwrap();
            let mut count = 0;
            let mut flags = out.hdr.characteristics.get();
            for part in iter.as_slice() {
                count += part.members.len();
                flags |= part.hdr.characteristics.get();
            }
            out.hdr.characteristics.set(flags);

            // Leave room for synthetic chunks so adding a single thunk
            // table doesn't reallocate and copy all of .text's members.
            out.members.reserve(count + ctx.chunk_locations.len());
            extend_batches(&mut out.members, iter.map(|p| p.members));
            out
        })
        .collect()
}

impl Location {
    fn append_pdata(&mut self, loc: Location) {
        if loc.size == 0 {
            return;
        }
        if self.size == 0 {
            *self = loc;
            return;
        }
        if add(self.addr.rva, self.size) != loc.addr.rva {
            fatal!("non-contiguous .pdata records");
        }
        self.size = add(self.size, loc.size);
    }
}

/// Give synthetic chunks and ordinary input contributions the same
/// section assignment before applying /merge.
pub fn create_output_sections<E: Target>(ctx: &mut Context<E>) -> Vec<OutputSection> {
    use ChunkId as C;

    let _t = ctx.timer("bin_sections");
    let mut sections = bin_sections(ctx);
    if let Some(tls) = sections.iter().find(|o| o.name == b".tls") {
        ctx.tls_alignment = tls.members.iter().map(Member::alignment).max().unwrap_or(1);
    }

    if ctx.args.mingw {
        // The CRT walks these lists from a -1 marker to a null pointer.
        for (name, start, end) in
            [(b".ctors", C::Ctors, C::CtorsEnd), (b".dtors", C::Dtors, C::DtorsEnd)]
        {
            add_chunk(&mut sections, start, name, 8, 8, RDATA);
            let list = sections.iter_mut().find(|s| s.name == name).unwrap();
            list.members.rotate_right(1);
            list.push(Piece::Synthetic(end), 8, 8, RDATA);
        }
        if !ctx.pseudo_relocs.is_empty() {
            let size = 12 * (1 + ctx.pseudo_relocs.len() as u32);
            add_chunk(&mut sections, C::PseudoRelocs, b".rdata", size, 4, RDATA);
        }
    }
    let local_size = u32::try_from(ctx.local_imports.len() * 8)
        .unwrap_or_else(|_| fatal!("local import table too large"));
    let delay = &ctx.delay_imports;
    add_chunk(&mut sections, C::LocalIat, b".rdata", local_size, 8, RDATA);
    add_chunk(&mut sections, C::Imports, b".idata", ctx.imports.size(), 8, RDATA);
    add_chunk(&mut sections, C::Delay, b".didat", delay.size(), 8, RDATA);
    add_chunk(&mut sections, C::DelayIat, b".data", delay.data_size(), 8, DATA);
    add_chunk(&mut sections, C::DelayPdata, b".pdata", delay.pdata_size::<E>(), 4, RDATA);
    add_chunk(&mut sections, C::Exports, b".edata", ctx.exports.size(), 4, RDATA);
    add_chunk(&mut sections, C::Guard, b".rdata", ctx.guard.size(), 4, RDATA);
    add_chunk(&mut sections, C::Debug, b".rdata", debug::size(&ctx.args), 4, RDATA);
    add_chunk(&mut sections, C::Resources, b".rsrc", ctx.resources.size(), 8, RDATA);
    sections
}

fn add_chunk(
    sections: &mut Vec<OutputSection>,
    id: ChunkId,
    name: &[u8],
    size: u32,
    align: u32,
    flags: u32,
) {
    if size == 0 {
        return;
    }
    let i = sections.iter().position(|s| s.name == name).unwrap_or_else(|| {
        sections.push(OutputSection::new(name));
        sections.len() - 1
    });
    sections[i].push(Piece::Synthetic(id), size, align, flags);
}

// Complete each group before applying /merge. In particular the
// delay-load stub's unwind record must follow the input .pdata
// contributions directly, even if both end up inside .rdata.
fn merge_sections(mut groups: Vec<OutputSection>, args: &Args) -> Vec<OutputSection> {
    let mut merged = HashMap::new();
    for group in &mut groups {
        let name = output_name(args, &group.name);
        let (out, parts) =
            merged.entry(name).or_insert_with(|| (OutputSection::new(name), Vec::new()));

        // /merge keeps the permissions of the destination. A writable
        // TLS template merged into .rdata must not make the CRT's
        // callback pointers writable. Collect the content bits from
        // every source so that we can still move BSS to the end.
        let old = out.hdr.characteristics.get();
        let new = group.hdr.characteristics.get();
        let attrs = if parts.is_empty() || group.name == name { new } else { old };
        out.hdr.characteristics.set((attrs & ATTRS) | ((old | new) & CONTENTS));

        // TLS accesses use SECREL from the output section's start.
        // The loader copies the template from _tls_start, so prepend
        // .tls even when other groups have already joined this section.
        let members = std::mem::take(&mut group.members);
        if group.name == b".tls" {
            parts.insert(0, members);
        } else {
            parts.push(members);
        }
    }

    // Avoid repeatedly growing the member array when e.g. .xdata
    // is merged into .rdata. Reuse the first array when it fits.
    let mut sections = Vec::with_capacity(merged.len() + 1);
    for (mut out, mut parts) in merged.into_values() {
        let len = parts.iter().map(Vec::len).sum();
        out.members =
            if parts[0].capacity() >= len { parts.remove(0) } else { Vec::with_capacity(len) };
        for part in parts {
            out.members.par_extend(part.into_par_iter().with_min_len(GROUP_SIZE));
        }
        sections.push(out);
    }
    sections
}

pub fn assign_addresses<E: Target>(ctx: &mut Context<E>, groups: Vec<OutputSection>) {
    let _t = ctx.timer("assign_addresses");
    let mut sections = merge_sections(groups, &ctx.args);

    // GNU strip removes DWARF without moving the remaining sections.
    // Reserve a place for .reloc before DWARF so stripping leaves no gap.
    sections.push(OutputSection::new(b".reloc"));
    sections.sort_by(|a, b| order(a).cmp(&order(b)).then(a.name.cmp(&b.name)));
    let reloc = sections.iter().rposition(|s| s.name == b".reloc").unwrap();

    let last_code =
        sections.iter().rposition(|s| s.hdr.characteristics.get() & IMAGE_SCN_CNT_CODE != 0);
    let mut pending = Vec::new();
    ctx.headers_size = align_to(header_size(sections.len()), ctx.args.file_align);
    ctx.file_size = ctx.headers_size;
    ctx.image_size = align_to(ctx.headers_size, ctx.args.section_align);

    // Compute each section's size once its starting address is known.
    // Only the sections preceding .reloc contribute base relocations.
    ctx.output_sections.reserve(sections.len());
    for (i, mut out) in sections.into_iter().enumerate() {
        if i == reloc {
            // An empty guard table has an absolute null pointer.
            // Finalize its symbols before collecting base relocations.
            GuardTables::finalize(ctx);
            ctx.relocs = reloc::collect(ctx);
            if ctx.relocs.is_empty() {
                continue;
            }
            let size = u32::try_from(ctx.relocs.len())
                .unwrap_or_else(|_| fatal!("base relocation table too large"));
            out.push(Piece::Synthetic(ChunkId::Reloc), size, 4, RDATA | IMAGE_SCN_MEM_DISCARDABLE);
        }
        let thunks = out.layout(ctx, last_code == Some(i));
        if thunks.end() != 0 {
            pending.push((ctx.output_sections.len(), thunks));
        }
        ctx.output_sections.push(out);
    }
    // All forward branch targets now have addresses.
    for (i, thunks) in pending {
        ctx.output_sections[i].thunks = thunks.resolve(ctx);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::Relaxed;

    use super::*;

    #[test]
    fn merge_chain_with_implicit_edges() {
        let mut args = Args::default();
        args.directives.merges.insert(".rdata".into(), ".bss".into());
        assert_eq!(output_name(&args, b".xdata"), b".data");
    }

    #[test]
    fn bin_order_and_addresses() {
        use crate::arch::X86_64;
        use crate::input_files::{FileId, Input, InputFile};

        // Equal names must stay in input order, even within a file or
        // across a worker boundary. Place .pdata in the same section.
        let names = [*b".rdata$Z", *b".pdata$A", *b".rdata$A", *b".rdata$A"];
        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(names.len() as u16),
            ..Default::default()
        };
        let mut buf = header.as_bytes().to_vec();
        let offset = buf.len() + names.len() * size_of::<SectionHeader>();
        for name in names {
            let hdr = SectionHeader {
                name,
                size: U32::new(12),
                data_offset: U32::new(offset as u32),
                characteristics: U32::new(RDATA | IMAGE_SCN_ALIGN_4BYTES),
                ..Default::default()
            };
            buf.extend_from_slice(hdr.as_bytes());
        }
        buf.extend_from_slice(&[0; 12]);
        let input =
            Input { name: b"test.obj", archive: None, data: mold_common::mem::leak_bytes(buf) };
        let mut args = Args { section_align: 4096, file_align: 512, icf: true, ..Args::default() };
        args.directives.merges.insert(".pdata".into(), ".rdata".into());
        let mut ctx = Context::<X86_64>::new(args);
        let n = 129;
        for i in 0..=n {
            let mut file = InputFile::parse::<X86_64>(input, false).unwrap();
            file.parse_sections().unwrap();
            for (j, sec) in file.sections.iter_mut().enumerate() {
                sec.live.store(true, Relaxed);
                // Fold the last file into the first one.
                if i == n {
                    sec.set_replacement(SectionId::new(FileId(0), j));
                }
            }
            ctx.push_object(file);
        }

        let mut groups = create_output_sections(&mut ctx);
        add_chunk(&mut groups, ChunkId::DelayPdata, b".pdata", 12, 4, RDATA);
        assign_addresses(&mut ctx, groups);
        assert_eq!(ctx.pdata.size, 12 * (n + 1));
        for (i, sec) in ctx.files[0].sections.iter().enumerate() {
            let folded = SectionId::new(FileId(n), i);
            assert_eq!(sec.assigned_addr(), folded.addr(&ctx.files));
            assert_eq!(folded.output_section(&ctx.files), sec.assigned_addr().map(|a| a.section));
        }
        for (i, file) in (0..n).zip(&ctx.files) {
            let order = [3 * n + 1 + i, i, n + 1 + 2 * i, n + 2 + 2 * i];
            for (sec, index) in file.sections.iter().zip(order) {
                assert_eq!(sec.assigned_addr().unwrap().offset, index * 12);
            }
        }
    }

    #[test]
    fn file_padding_stops_at_bss() {
        use crate::arch::X86_64;
        use crate::chunks::imports::{Import, Imports, test_import};

        let mut ctx = Context::<X86_64>::new(Args {
            file_align: 512,
            section_align: 4096,
            ..Args::default()
        });
        let f = Import::test(&mut ctx.symbols, test_import(b"a.dll", b"f", 0), true);
        ctx.imports = Imports::new(&[f], &[]);
        let piece = Piece::Synthetic(ChunkId::Thunks);
        let mut out = OutputSection::new(b".text");
        out.push(piece, 16, 16, IMAGE_SCN_CNT_UNINITIALIZED_DATA);
        out.push(piece, 6, 1, CODE);
        out.layout(&mut ctx, true);
        let mut buf = vec![0; out.hdr.size.get() as usize];
        out.write_to(&ctx, &mut buf);
        assert_eq!(&buf[..2], &[0xff, 0x25]);
        assert_eq!(&buf[6..16], &[0xcc; 10]);
        assert_eq!(&buf[16..], &[0; 496]);

        let mut out = OutputSection::new(b".text");
        out.push(piece, 6, 1, CODE);
        out.push(piece, 0, 4096, CODE);
        out.layout(&mut ctx, true);
        assert_eq!(out.hdr.size.get(), 512);
        assert_eq!(out.hdr.virtual_size.get(), 4096);
        out.write_to(&ctx, &mut buf);
        assert_eq!(&buf[6..], &[0xcc; 506]);
    }

    #[test]
    fn parallel_layout_matches_sequential() {
        let mut section = OutputSection::new(b".rdata");
        let piece = Piece::Synthetic(ChunkId::DelayPdata);
        // A table straddling a block boundary, followed by a member
        // with a stronger alignment in the second block.
        section.push(piece, 4, 4, RDATA);
        for _ in 0..GROUP_SIZE + 1 {
            section.push(piece, 12, 4, RDATA);
        }
        for i in 0..30000 {
            section.push(piece, i % 17, 1 << (i % 13), RDATA);
        }
        let mut ctx = Context::<crate::arch::X86_64>::new(Args::default());
        let size = assign_offsets(&mut ctx, Address::default(), &mut section.members);
        let mut offset = 0u32;
        for m in &section.members {
            offset = offset.next_multiple_of(m.alignment());
            assert_eq!(m.offset, offset);
            offset += m.size;
        }
        assert_eq!(size, offset);
    }
}
