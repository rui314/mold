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
use crate::chunks::headers::header_size;
use crate::chunks::{self, ChunkId, Location, debug};
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::input_sections::SectionId;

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
    code: bool,
    uninitialized: bool,
    pdata: bool,
}

impl Member {
    fn alignment(&self) -> u32 {
        1 << self.p2align
    }
}

pub struct OutputSection {
    pub name: Vec<u8>,
    pub hdr: SectionHeader,
    pub members: Vec<Member>,
}

#[cold]
fn too_large() -> ! {
    fatal!("PE image exceeds 4 GiB");
}

pub fn add(a: u32, b: u32) -> u32 {
    a.checked_add(b).unwrap_or_else(|| too_large())
}

fn align_to(val: u32, align: u32) -> u32 {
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

fn order(name: &[u8]) -> u8 {
    match name {
        b".text" => 0,
        b".rdata" => 1,
        b".data" => 2,
        b".pdata" => 3,
        b".tls" => 4,
        b".rsrc" => 6,
        b".reloc" => 7,
        _ if name.starts_with(b".debug_") => 8,
        _ => 5,
    }
}

impl OutputSection {
    pub fn new(name: &[u8]) -> Self {
        let mut hdr = SectionHeader::default();
        let n = name.len().min(8);
        hdr.name[..n].copy_from_slice(&name[..n]);
        Self { name: name.to_vec(), hdr, members: vec![] }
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

    fn compute_size(&mut self, args: &Args) {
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
        if let Some(attrs) = args.directives.section_flags.get(&self.name) {
            flags = (flags & CONTENTS) | attrs;
        }
        self.hdr.characteristics.set(flags);

        let offset = assign_offsets(&mut self.members);
        // Keep an address for symbols in an otherwise empty section.
        self.hdr.virtual_size.set(offset.max(1));
        let (members, _) = self.file_members();
        let end = members.last().map_or(0, |m| m.offset + m.size);
        self.hdr.size.set(align_to(end, args.file_align));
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
    }
}

// Aligning the start of each parallel block to the largest alignment
// within it could insert padding in the middle of a table, e.g. between
// two .pdata records if .pdata is merged with .rdata. Give every member
// exactly the offset it would have in a sequential layout.
fn assign_offsets(members: &mut [Member]) -> u32 {
    fn place(members: &mut [Member], mut offset: u32) -> u32 {
        for m in members {
            m.offset = align_to(offset, m.alignment());
            offset = add(m.offset, m.size);
        }
        offset
    }

    if members.len() <= GROUP_SIZE {
        return place(members, 0);
    }

    // PE members store their offsets directly, so the placement pass
    // needs a mutable slice of each group.
    let (starts, size) = group_offsets(members, |members| {
        let mut group = Group::default();
        for m in members {
            group.append(m.size as u64, m.alignment() as u64, 0);
        }
        group
    });
    let size = u32::try_from(size).unwrap_or_else(|_| too_large());
    members.par_chunks_mut(GROUP_SIZE).zip(starts).for_each(|(block, start)| {
        place(block, start as u32);
    });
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
pub fn create_output_sections<E: Target>(ctx: &mut Context<E>) {
    use ChunkId as C;

    let _t = ctx.timer("bin_sections");
    ctx.output_sections = bin_sections(ctx);
    let sections = &mut ctx.output_sections;
    if let Some(tls) = sections.iter().find(|o| o.name == b".tls") {
        ctx.tls_alignment = tls.members.iter().map(Member::alignment).max().unwrap_or(1);
    }

    if ctx.args.mingw {
        // The CRT walks these lists from a -1 marker to a null pointer.
        for (name, start, end) in
            [(b".ctors", C::Ctors, C::CtorsEnd), (b".dtors", C::Dtors, C::DtorsEnd)]
        {
            add_chunk(sections, start, name, 8, 8, RDATA);
            let list = sections.iter_mut().find(|s| s.name == name).unwrap();
            list.members.rotate_right(1);
            list.push(Piece::Synthetic(end), 8, 8, RDATA);
        }
        if !ctx.pseudo_relocs.is_empty() {
            let size = 12 * (1 + ctx.pseudo_relocs.len() as u32);
            add_chunk(sections, C::PseudoRelocs, b".rdata", size, 4, RDATA);
        }
    }
    let local_size = u32::try_from(ctx.local_imports.len() * 8)
        .unwrap_or_else(|_| fatal!("local import table too large"));
    let delay = &ctx.delay_imports;
    add_chunk(sections, C::LocalIat, b".rdata", local_size, 8, RDATA);
    add_chunk(sections, C::Imports, b".idata", ctx.imports.size(), 8, RDATA);
    add_chunk(sections, C::Thunks, b".text", ctx.imports.thunk_size::<E>(), 16, CODE);
    add_chunk(sections, C::Delay, b".didat", delay.size(), 8, RDATA);
    add_chunk(sections, C::DelayIat, b".data", delay.data_size(), 8, DATA);
    add_chunk(sections, C::DelayThunks, b".text", delay.thunk_size::<E>(), 16, CODE);
    add_chunk(sections, C::DelayPdata, b".pdata", delay.pdata_size::<E>(), 4, RDATA);
    add_chunk(sections, C::Exports, b".edata", ctx.exports.size(), 4, RDATA);
    add_chunk(sections, C::Guard, b".rdata", ctx.guard.size(), 4, RDATA);
    add_chunk(sections, C::Debug, b".rdata", debug::size(&ctx.args), 4, RDATA);
    add_chunk(sections, C::Resources, b".rsrc", ctx.resources.size(), 8, RDATA);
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
fn merge_sections(sections: &mut Vec<OutputSection>, args: &Args) {
    let mut groups = std::mem::take(sections);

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
    for (mut out, mut parts) in merged.into_values() {
        let len = parts.iter().map(Vec::len).sum();
        out.members =
            if parts[0].capacity() >= len { parts.remove(0) } else { Vec::with_capacity(len) };
        for part in parts {
            out.members.par_extend(part.into_par_iter().with_min_len(GROUP_SIZE));
        }
        sections.push(out);
    }
}

pub fn assign_addresses<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("assign_addresses");
    merge_sections(&mut ctx.output_sections, &ctx.args);
    ctx.output_sections
        .sort_by(|a, b| order(&a.name).cmp(&order(&b.name)).then(a.name.cmp(&b.name)));
    ctx.output_sections.par_iter_mut().for_each(|s| s.compute_size(&ctx.args));
    // Reserve a header slot for the base relocation table. Its
    // exact size depends on the RVAs we are about to assign.
    ctx.headers_size = align_to(header_size(ctx.output_sections.len() + 1), ctx.args.file_align);
    place_sections(ctx);
    assign_members(ctx, 0);
}

fn place_sections<E: Target>(ctx: &mut Context<E>) {
    ctx.file_size = ctx.headers_size;
    ctx.image_size = align_to(ctx.headers_size, ctx.args.section_align);
    for out in &mut ctx.output_sections {
        out.hdr.virtual_address.set(ctx.image_size);
        if out.hdr.size.get() != 0 {
            out.hdr.data_offset.set(ctx.file_size);
        }
        ctx.file_size = add(ctx.file_size, out.hdr.size.get());
        ctx.image_size =
            align_to(add(ctx.image_size, out.hdr.virtual_size.get()), ctx.args.section_align);
    }
}

// Members of the sections before start keep their addresses.
fn assign_members<E: Target>(ctx: &mut Context<E>, start: usize) {
    // Assign input addresses in parallel both across and within
    // output sections. Only the linker-created pieces and the
    // extent of the exception directory need a second pass.
    #[derive(Default)]
    struct Locations {
        chunks: Vec<(ChunkId, Location)>,
        pdata: Location,
    }

    let files = &ctx.files;
    let parts: Vec<_> = ctx
        .output_sections
        .par_iter()
        .enumerate()
        .skip(start)
        .flat_map(|(i, out)| {
            let base =
                Address { rva: out.hdr.virtual_address.get(), section: i as u16 + 1, offset: 0 };
            out.members.par_iter().fold(Locations::default, move |mut part, m| {
                let addr = base.plus(m.offset);
                let loc = || Location {
                    addr,
                    file_offset: add(out.hdr.data_offset.get(), m.offset),
                    size: m.size,
                };
                match m.piece {
                    Piece::Input(id) => id.get(files).set_addr(addr),
                    Piece::Synthetic(id) => part.chunks.push((id, loc())),
                }
                if m.pdata {
                    part.pdata.append_pdata(loc());
                }
                part
            })
        })
        .collect();

    // Rayon preserves member order, including across a split in
    // the middle of the exception table.
    for part in parts {
        ctx.pdata.append_pdata(part.pdata);
        for (id, loc) in part.chunks {
            *ctx.chunk_location_mut(id) = loc;
        }
    }
}

pub fn add_relocs<E: Target>(ctx: &mut Context<E>) {
    let size = u32::try_from(ctx.relocs.len())
        .unwrap_or_else(|_| fatal!("base relocation table too large"));
    if size == 0 {
        return;
    }
    let mut out = OutputSection::new(b".reloc");
    out.push(Piece::Synthetic(ChunkId::Reloc), size, 4, RDATA | IMAGE_SCN_MEM_DISCARDABLE);
    out.compute_size(&ctx.args);

    // The loader requires the sections of an image to be adjacent.
    // Put .reloc before DWARF so that strip(1) doesn't leave a hole.
    let i = ctx.output_sections.partition_point(|s| order(&s.name) <= order(b".reloc"));
    ctx.output_sections.insert(i, out);
    place_sections(ctx);
    assign_members(ctx, i);

    // Symbols defined in DWARF sections have moved with them.
    if let [reloc, dwarf, ..] = &ctx.output_sections[i..] {
        let delta = dwarf.hdr.virtual_address.get() - reloc.hdr.virtual_address.get();
        ctx.symbols.update(|sym| {
            if let Some(addr) = &mut sym.addr
                && addr.has_section()
                && addr.section as usize > i
            {
                addr.section += 1;
                addr.rva = addr.rva.wrapping_add(delta);
            }
        });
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

        create_output_sections(&mut ctx);
        add_chunk(&mut ctx.output_sections, ChunkId::DelayPdata, b".pdata", 12, 4, RDATA);
        assign_addresses(&mut ctx);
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
    fn relocs_precede_dwarf() {
        use crate::arch::X86_64;

        let args = Args { section_align: 4096, file_align: 512, ..Args::default() };
        let mut ctx = Context::<X86_64>::new(args);
        for (id, name) in [
            (ChunkId::Imports, b".debug_info".as_slice()),
            (ChunkId::Thunks, b".text"),
            (ChunkId::Exports, b".foo"),
        ] {
            add_chunk(&mut ctx.output_sections, id, name, 5000, 1, RDATA);
        }
        assign_addresses(&mut ctx);
        let foo = ctx.symbols.intern(b"foo");
        let dwarf = ctx.symbols.intern(b"dwarf");
        let base = ctx.symbols.intern(b"__ImageBase");
        let image_base = Address { rva: 0, section: u16::MAX, offset: 0 };
        ctx.symbols[foo].addr = Some(ctx.chunk_location(ChunkId::Exports).addr);
        ctx.symbols[dwarf].addr = Some(ctx.chunk_location(ChunkId::Imports).addr);
        ctx.symbols[base].addr = Some(image_base);
        ctx.relocs = vec![0; 12];
        add_relocs(&mut ctx);

        let names: Vec<_> = ctx.output_sections.iter().map(|s| s.name.as_slice()).collect();
        assert_eq!(names, [b".text".as_slice(), b".foo", b".reloc", b".debug_info"]);

        let (mut rva, mut file_offset) = (4096, ctx.headers_size);
        for (i, out) in ctx.output_sections.iter().enumerate() {
            let Piece::Synthetic(id) = out.members[0].piece else { unreachable!() };
            let loc = ctx.chunk_location(id);
            assert_eq!(loc.addr, Address { rva, section: i as u16 + 1, offset: 0 });
            assert_eq!(loc.file_offset, file_offset);
            rva += out.hdr.virtual_size.get().next_multiple_of(4096);
            file_offset += out.hdr.size.get();
        }
        assert_eq!((ctx.image_size, ctx.file_size), (rva, file_offset));

        // Only the symbol defined in DWARF has moved.
        assert_eq!(ctx.symbols[foo].addr, Some(ctx.chunk_location(ChunkId::Exports).addr));
        assert_eq!(ctx.symbols[dwarf].addr, Some(ctx.chunk_location(ChunkId::Imports).addr));
        assert_eq!(ctx.symbols[base].addr, Some(image_base));
    }

    #[test]
    fn file_padding_stops_at_bss() {
        use crate::arch::X86_64;
        use crate::chunks::imports::{Import, Imports, test_import};

        let mut ctx = Context::<X86_64>::new(Args { file_align: 512, ..Args::default() });
        let f = Import::test(&mut ctx.symbols, test_import(b"a.dll", b"f", 0), true);
        ctx.imports = Imports::new(&[f], &[]);
        let piece = Piece::Synthetic(ChunkId::Thunks);
        let mut out = OutputSection::new(b".text");
        out.push(piece, 16, 16, IMAGE_SCN_CNT_UNINITIALIZED_DATA);
        out.push(piece, 6, 1, CODE);
        out.compute_size(&ctx.args);
        let mut buf = vec![0; out.hdr.size.get() as usize];
        out.write_to(&ctx, &mut buf);
        assert_eq!(&buf[..2], &[0xff, 0x25]);
        assert_eq!(&buf[6..16], &[0xcc; 10]);
        assert_eq!(&buf[16..], &[0; 496]);

        let mut out = OutputSection::new(b".text");
        out.push(piece, 6, 1, CODE);
        out.push(piece, 0, 4096, CODE);
        out.compute_size(&ctx.args);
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
        let size = assign_offsets(&mut section.members);
        let mut offset = 0u32;
        for m in &section.members {
            offset = offset.next_multiple_of(m.alignment());
            assert_eq!(m.offset, offset);
            offset += m.size;
        }
        assert_eq!(size, offset);
    }
}
