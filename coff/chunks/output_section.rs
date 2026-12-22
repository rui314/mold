//! Groups input sections by PE name. In particular, .CRT$XCA, .CRT$XCU
//! and .CRT$XCZ are three ordered contributions to a single .CRT, even
//! when a /merge option puts the entire list in .rdata.

use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::fatal;
use mold_common::parallel::for_each_range_mut;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::headers::header_size;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkId {
    LocalIat,
    Imports,
    Thunks,
    Delay,
    DelayIat,
    DelayThunks,
    DelayPdata,
    Exports,
    Guard,
    Debug,
    Resources,
    Reloc,
}

#[derive(Clone, Copy, Default)]
pub struct Location {
    pub addr: Address,
    pub file_offset: u32,
    pub size: u32,
}

#[derive(Clone, Copy, Debug)]
pub enum Piece {
    Input(SectionId),
    Synthetic(ChunkId),
}

pub struct Member {
    pub piece: Piece,
    pub offset: u32,
    pub size: u32,
    align: u32,
    code: bool,
    uninitialized: bool,
    pdata: bool,
}

pub struct OutputSection {
    pub name: Vec<u8>,
    pub hdr: SectionHeader,
    pub members: Vec<Member>,
}

pub struct Layout {
    pub sections: Vec<OutputSection>,
    locations: [Location; ChunkId::Reloc as usize + 1],
    pub headers_size: u32,
    pub file_size: u32,
    pub image_size: u32,
    pub tls_alignment: u32,
    pub pdata: Location,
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

pub(crate) fn output_name<'a>(args: &'a Args, original: &'a [u8]) -> &'a [u8] {
    let mut name = name_without_suffix(original);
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
        _ => 5,
    }
}

impl OutputSection {
    fn new(name: &[u8]) -> Self {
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
        self.members.push(Member { piece, size, offset: 0, align, code, uninitialized, pdata });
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

    pub fn write_to<E: Target>(&self, buf: &mut [u8], write: impl Fn(Piece, &mut [u8]) + Sync) {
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
                    write(m.piece, own);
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
            m.offset = align_to(offset, m.align);
            offset = add(m.offset, m.size);
        }
        offset
    }

    const BLOCK: usize = 4096;
    if members.len() <= BLOCK {
        return place(members, 0);
    }

    // Each block maps its initial offset x to align_to(x + head, align)
    // + tail. When the alignment increases, round the tail up to the old
    // alignment before moving it inside the new alignment operation. This
    // is exact because each larger alignment is a multiple of the smaller.
    let blocks: Vec<_> = members
        .par_chunks(BLOCK)
        .map(|block| {
            let (mut head, mut align, mut tail) = (0, 1, 0);
            for m in block {
                if m.align > align {
                    head = add(head, align_to(tail, align));
                    align = m.align;
                    tail = m.size;
                } else {
                    tail = add(align_to(tail, m.align), m.size);
                }
            }
            (head, align, tail)
        })
        .collect();
    let mut offset = 0;
    let starts: Vec<_> = blocks
        .into_iter()
        .map(|(head, align, tail)| {
            let start = offset;
            offset = add(align_to(add(offset, head), align), tail);
            start
        })
        .collect();
    members.par_chunks_mut(BLOCK).zip(starts).for_each(|(block, start)| {
        place(block, start);
    });
    offset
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
        .filter(|(_, sec)| sec.is_output())
        .fold(HashMap::new, |mut groups, (id, sec)| {
            let out = groups
                .entry(sec.name)
                .or_insert_with(|| OutputSection::new(name_without_suffix(sec.name)));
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
        let base = name_without_suffix(name);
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
            let mut flags = out.hdr.characteristics.get();
            out.members.reserve(iter.as_slice().iter().map(|p| p.members.len()).sum());
            for mut part in iter {
                flags |= part.hdr.characteristics.get();
                out.members.append(&mut part.members);
            }
            out.hdr.characteristics.set(flags);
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

impl Layout {
    pub fn new<E: Target>(ctx: &Context<E>) -> Self {
        let _t = ctx.timer("bin_sections");
        let mut layout = Self {
            sections: bin_sections(ctx),
            locations: [Location::default(); ChunkId::Reloc as usize + 1],
            headers_size: 0,
            file_size: 0,
            image_size: 0,
            tls_alignment: 1,
            pdata: Location::default(),
        };
        if let Some(tls) = layout.sections.iter().find(|o| o.name == b".tls") {
            layout.tls_alignment = tls.members.iter().map(|m| m.align).max().unwrap_or(1);
        }
        layout
    }

    fn section(&mut self, name: &[u8]) -> &mut OutputSection {
        let i = self.sections.iter().position(|s| s.name == name).unwrap_or_else(|| {
            self.sections.push(OutputSection::new(name));
            self.sections.len() - 1
        });
        &mut self.sections[i]
    }

    pub fn add_chunk(&mut self, id: ChunkId, name: &[u8], size: u32, align: u32, flags: u32) {
        if size != 0 {
            self.section(name).push(Piece::Synthetic(id), size, align, flags);
        }
    }

    // Complete each group before applying /merge. In particular the
    // delay-load stub's unwind record must follow the input .pdata
    // contributions directly, even if both end up inside .rdata.
    fn merge_sections(&mut self, args: &Args) {
        let mut groups = std::mem::take(&mut self.sections);

        let mut indices = HashMap::new();
        for group in &mut groups {
            let name = output_name(args, &group.name);
            let index = *indices.entry(name).or_insert_with(|| {
                self.sections.push(OutputSection::new(name));
                self.sections.len() - 1
            });
            let out = &mut self.sections[index];
            // /merge keeps the permissions of the destination. A writable
            // TLS template merged into .rdata must not make the CRT's
            // callback pointers writable. Collect the content bits from
            // every source so that we can still move BSS to the end.
            let old = out.hdr.characteristics.get();
            let new = group.hdr.characteristics.get();
            let attrs = if out.members.is_empty() || group.name == name { new } else { old };
            out.hdr.characteristics.set((attrs & ATTRS) | ((old | new) & CONTENTS));

            // TLS accesses use SECREL from the output section's start.
            // The loader copies the template from _tls_start, so prepend
            // .tls even when other groups have already joined this section.
            if out.members.is_empty() || group.name == b".tls" {
                std::mem::swap(&mut out.members, &mut group.members);
            }
            out.members.append(&mut group.members);
        }
    }

    pub fn location(&self, id: ChunkId) -> Location {
        self.locations[id as usize]
    }

    pub fn header_records(&self) -> Vec<SectionHeader> {
        self.sections.iter().map(|s| s.hdr).collect()
    }

    pub fn assign_addresses<E: Target>(&mut self, ctx: &Context<E>) {
        let _t = ctx.timer("assign_addresses");
        self.merge_sections(&ctx.args);
        self.sections.sort_by(|a, b| order(&a.name).cmp(&order(&b.name)).then(a.name.cmp(&b.name)));
        self.sections.par_iter_mut().for_each(|s| s.compute_size(&ctx.args));
        // Reserve a header slot for the base relocation table. Its
        // exact size depends on the RVAs we are about to assign.
        self.headers_size = align_to(header_size(self.sections.len() + 1), ctx.args.file_align);
        self.file_size = self.headers_size;
        self.image_size = align_to(self.headers_size, ctx.args.section_align);
        for out in &mut self.sections {
            out.hdr.virtual_address.set(self.image_size);
            if out.hdr.size.get() != 0 {
                out.hdr.data_offset.set(self.file_size);
            }
            self.file_size = add(self.file_size, out.hdr.size.get());
            self.image_size =
                align_to(add(self.image_size, out.hdr.virtual_size.get()), ctx.args.section_align);
        }
        self.assign_members(ctx);

        if !ctx.args.icf {
            return;
        }
        // ICF points every loser directly at its representative, whose
        // address is now known.
        ctx.par_objects().flat_map(|(_, f)| &f.sections).for_each(|sec| {
            if let Some(id) = sec.replacement()
                && let Some(addr) = ctx.section(id).addr()
            {
                sec.set_addr(addr);
            }
        });
    }

    fn assign_members<E: Target>(&mut self, ctx: &Context<E>) {
        // Assign input addresses in parallel both across and within
        // output sections. Only the linker-created pieces and the
        // extent of the exception directory need a second pass.
        #[derive(Default)]
        struct Locations {
            chunks: Vec<(ChunkId, Location)>,
            pdata: Location,
        }

        let parts: Vec<_> = self
            .sections
            .par_iter()
            .enumerate()
            .flat_map(|(i, out)| {
                let base = Address {
                    rva: out.hdr.virtual_address.get(),
                    section: i as u16 + 1,
                    offset: 0,
                };
                out.members.par_iter().fold(Locations::default, move |mut part, m| {
                    let addr = base.plus(m.offset);
                    let loc = || Location {
                        addr,
                        file_offset: add(out.hdr.data_offset.get(), m.offset),
                        size: m.size,
                    };
                    match m.piece {
                        Piece::Input(id) => ctx.section(id).set_addr(addr),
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
            self.pdata.append_pdata(part.pdata);
            for (id, loc) in part.chunks {
                self.locations[id as usize] = loc;
            }
        }
    }

    pub fn add_relocs(&mut self, args: &Args, size: u32) {
        if size == 0 {
            return;
        }
        let mut out = OutputSection::new(b".reloc");
        out.push(Piece::Synthetic(ChunkId::Reloc), size, 4, RDATA | IMAGE_SCN_MEM_DISCARDABLE);
        out.compute_size(args);
        out.hdr.virtual_address.set(self.image_size);
        out.hdr.data_offset.set(self.file_size);
        self.locations[ChunkId::Reloc as usize] = Location {
            addr: Address {
                section: self.sections.len() as u16 + 1,
                rva: self.image_size,
                offset: 0,
            },
            file_offset: self.file_size,
            size,
        };
        self.file_size = add(self.file_size, out.hdr.size.get());
        self.image_size = align_to(add(self.image_size, size), args.section_align);
        self.sections.push(out);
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

        let mut layout = Layout::new(&ctx);
        layout.add_chunk(ChunkId::DelayPdata, b".pdata", 12, 4, RDATA);
        layout.assign_addresses(&ctx);
        assert_eq!(layout.pdata.size, 12 * (n + 1));
        for (a, b) in ctx.files[0].sections.iter().zip(&ctx.files[n as usize].sections) {
            assert_eq!(a.addr(), b.addr());
        }
        for (i, file) in (0..n).zip(&ctx.files) {
            let order = [3 * n + 1 + i, i, n + 1 + 2 * i, n + 2 + 2 * i];
            for (sec, index) in file.sections.iter().zip(order) {
                assert_eq!(sec.addr().unwrap().offset, index * 12);
            }
        }
    }

    #[test]
    fn file_padding_stops_at_bss() {
        use crate::arch::X86_64;

        let args = Args { file_align: 512, ..Args::default() };
        let piece = Piece::Synthetic(ChunkId::Thunks);
        let mut out = OutputSection::new(b".text");
        out.push(piece, 16, 16, IMAGE_SCN_CNT_UNINITIALIZED_DATA);
        out.push(piece, 6, 1, CODE);
        out.compute_size(&args);
        let mut buf = vec![0; out.hdr.size.get() as usize];
        out.write_to::<X86_64>(&mut buf, |_, data| data.fill(1));
        assert_eq!(&buf[..6], &[1; 6]);
        assert_eq!(&buf[6..16], &[0xcc; 10]);
        assert_eq!(&buf[16..], &[0; 496]);

        let mut out = OutputSection::new(b".text");
        out.push(piece, 6, 1, CODE);
        out.push(piece, 0, 4096, CODE);
        out.compute_size(&args);
        assert_eq!(out.hdr.size.get(), 512);
        assert_eq!(out.hdr.virtual_size.get(), 4096);
        out.write_to::<X86_64>(&mut buf, |_, data| data.fill(1));
        assert_eq!(&buf[6..], &[0xcc; 506]);
    }

    #[test]
    fn parallel_layout_matches_sequential() {
        let mut section = OutputSection::new(b".rdata");
        let piece = Piece::Synthetic(ChunkId::DelayPdata);
        // A table straddling a block boundary, followed by a member
        // with a stronger alignment in the second block.
        section.push(piece, 4, 4, RDATA);
        for _ in 0..5000 {
            section.push(piece, 12, 4, RDATA);
        }
        for i in 0..30000 {
            section.push(piece, i % 17, 1 << (i % 13), RDATA);
        }
        let size = assign_offsets(&mut section.members);
        let mut offset = 0u32;
        for m in &section.members {
            offset = offset.next_multiple_of(m.align);
            assert_eq!(m.offset, offset);
            offset += m.size;
        }
        assert_eq!(size, offset);
    }
}
