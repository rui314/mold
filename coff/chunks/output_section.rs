//! Groups input sections by PE name. In particular, .CRT$XCA, .CRT$XCU
//! and .CRT$XCZ are three ordered contributions to a single .CRT, even
//! when a /merge option puts the entire list in .rdata.

use std::sync::atomic::Ordering::Relaxed;

use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::fatal;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::headers::header_size;
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::input_files::FileId;
use crate::input_sections::SectionId;
use crate::symbol::{Origin, SymbolId};

pub const CODE: u32 = IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_EXECUTE;
pub const RDATA: u32 = IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ;
pub const DATA: u32 = RDATA | IMAGE_SCN_MEM_WRITE;
const BSS: u32 = IMAGE_SCN_CNT_UNINITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE;
const CONTENTS: u32 =
    IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_CNT_UNINITIALIZED_DATA;
const ATTRS: u32 = IMAGE_SCN_MEM_READ
    | IMAGE_SCN_MEM_WRITE
    | IMAGE_SCN_MEM_EXECUTE
    | IMAGE_SCN_MEM_DISCARDABLE
    | IMAGE_SCN_MEM_SHARED
    | IMAGE_SCN_MEM_NOT_CACHED
    | IMAGE_SCN_MEM_NOT_PAGED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkId {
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
    Common(SymbolId),
    LocalImport(SymbolId),
    Synthetic(ChunkId),
}

pub struct Member {
    pub piece: Piece,
    pub offset: u32,
    pub size: u32,
    align: u32,
    pub code: bool,
    pub uninitialized: bool,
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

fn name_without_suffix(name: &[u8]) -> &[u8] {
    name.split(|&c| c == b'$').next().unwrap()
}

pub(crate) fn output_name<'a>(args: &'a Args, original: &'a [u8]) -> &'a [u8] {
    let mut name = name_without_suffix(original);
    // An acyclic chain can use each explicit /merge at most once.
    // Implicit merges may occur at several points along the chain.
    let mut remaining = args.directives.merges.len();
    loop {
        if let Some((_, dest)) =
            args.directives.merges.iter().find(|(src, _)| src.as_bytes() == name)
        {
            if remaining == 0 {
                fatal!("cycle in /merge directives for {}", display(original));
            }
            remaining -= 1;
            name = dest.as_bytes();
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
        let flags = flags & (CONTENTS | ATTRS);
        self.hdr.characteristics.set(self.hdr.characteristics.get() | flags);
        let code = flags & IMAGE_SCN_CNT_CODE != 0;
        let uninitialized = flags & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0;
        self.members.push(Member { piece, size, offset: 0, align, code, uninitialized });
    }

    fn compute_size(&mut self, args: &Args) {
        // BSS must be at the end so the loader can zero-fill it.
        if self.hdr.characteristics.get() & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
            self.members.sort_by_key(|m| m.uninitialized);
        }
        let mut flags = self.hdr.characteristics.get();
        if flags & (IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_CNT_CODE) != 0 {
            flags &= !IMAGE_SCN_CNT_UNINITIALIZED_DATA;
        }
        for (name, attrs) in &args.directives.section_flags {
            if name.as_bytes() == self.name {
                flags = (flags & CONTENTS) | attrs;
            }
        }
        self.hdr.characteristics.set(flags);

        let offset = assign_offsets(&mut self.members);
        // Keep an address for symbols in an otherwise empty section.
        self.hdr.virtual_size.set(offset.max(1));
        let end = self
            .members
            .iter()
            .rev()
            .find(|m| !m.uninitialized && m.size > 0)
            .map_or(0, |m| m.offset + m.size);
        self.hdr.size.set(align_to(end, args.file_align));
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

impl Layout {
    pub fn new<E: Target>(ctx: &Context<E>) -> Self {
        let _t = ctx.timers.start("bin_sections");
        let mut layout = Self {
            sections: vec![],
            locations: [Location::default(); ChunkId::Reloc as usize + 1],
            headers_size: 0,
            file_size: 0,
            image_size: 0,
            tls_alignment: 1,
            pdata: Location::default(),
        };
        // Sort by the entire input section name, including the part
        // after '$'. Input order breaks ties.
        let mut members: Vec<_> = ctx
            .files
            .par_iter()
            .enumerate()
            .filter(|(_, f)| f.alive)
            .flat_map_iter(|(i, file)| {
                file.sections
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_output())
                    .map(move |(j, sec)| (sec.name, SectionId::new(FileId(i as u32), j)))
            })
            .collect();
        members.par_sort_unstable();
        let mut indices = HashMap::new();
        for group in members.chunk_by(|a, b| a.0 == b.0) {
            let name = group[0].0;
            let base = name_without_suffix(name);
            let index = *indices.entry(base).or_insert_with(|| {
                layout.sections.push(OutputSection::new(base));
                layout.sections.len() - 1
            });
            let out = &mut layout.sections[index];
            for &(_, id) in group {
                let sec = ctx.section(id);
                if base == b".tls" {
                    layout.tls_alignment = layout.tls_alignment.max(sec.align);
                }
                let flags = match base {
                    b".CRT" | b".xdata" | b".pdata" | b".idata" | b".rsrc" => RDATA,
                    _ => sec.flags(),
                };
                // x64 RUNTIME_FUNCTION records are consecutive 12-byte
                // entries, even when an input requests stronger alignment.
                let align = if base == b".pdata" { 4 } else { sec.align };
                out.push(Piece::Input(id), sec.size(), align, flags);
            }
        }
        for (id, sym) in ctx.symbols.iter() {
            match sym.origin {
                Origin::Common(size) => {
                    let align = size.min(32).next_power_of_two();
                    layout.section(b".bss").push(Piece::Common(id), size, align, BSS);
                }
                Origin::LocalImport(_) if sym.referenced.load(Relaxed) => {
                    layout.section(b".rdata").push(Piece::LocalImport(id), 8, 8, RDATA);
                }
                _ => (),
            }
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

        // The compiler uses SECREL for TLS accesses. It measures from
        // the output section's start, but the loader copies only the
        // template starting at _tls_start. Keep those two bases equal
        // even after /merge, preserving the order of all .tls$ inputs.
        if let Some(i) = groups.iter().position(|g| g.name == b".tls") {
            groups[..=i].rotate_right(1);
        }

        let mut indices = HashMap::new();
        for group in &mut groups {
            let name = output_name(args, &group.name);
            let index = *indices.entry(name).or_insert_with(|| {
                self.sections.push(OutputSection::new(name));
                self.sections.len() - 1
            });
            let out = &mut self.sections[index];
            let flags = out.hdr.characteristics.get() | group.hdr.characteristics.get();
            out.hdr.characteristics.set(flags);
            if out.members.is_empty() {
                out.members = std::mem::take(&mut group.members);
            } else {
                out.members.append(&mut group.members);
            }
        }
    }

    pub fn location(&self, id: ChunkId) -> Location {
        self.locations[id as usize]
    }

    pub fn header_records(&self) -> Vec<SectionHeader> {
        self.sections.iter().map(|s| s.hdr).collect()
    }

    pub fn assign_addresses<E: Target>(&mut self, ctx: &mut Context<E>) {
        let _t = ctx.timers.start("assign_addresses");
        self.merge_sections(&ctx.args);
        self.sections.sort_by(|a, b| order(&a.name).cmp(&order(&b.name)).then(a.name.cmp(&b.name)));
        self.sections.par_iter_mut().for_each(|s| s.compute_size(&ctx.args));
        // Reserve a header slot for the base relocation table. Its
        // exact size depends on the RVAs we are about to assign.
        self.headers_size = align_to(header_size(self.sections.len() + 1), ctx.args.file_align);
        self.file_size = self.headers_size;
        self.image_size = align_to(self.headers_size, ctx.args.section_align);
        for (i, out) in self.sections.iter_mut().enumerate() {
            let section = i as u16 + 1;
            out.hdr.virtual_address.set(self.image_size);
            if out.hdr.size.get() != 0 {
                out.hdr.data_offset.set(self.file_size);
            }
            for m in &out.members {
                let addr =
                    Address { rva: add(self.image_size, m.offset), section, offset: m.offset };
                let loc =
                    Location { addr, file_offset: add(self.file_size, m.offset), size: m.size };
                let pdata = match m.piece {
                    Piece::Input(id) => {
                        let sec = ctx.section_mut(id);
                        sec.addr = Some(addr);
                        name_without_suffix(sec.name) == b".pdata"
                    }
                    Piece::Common(id) | Piece::LocalImport(id) => {
                        ctx.symbols[id].addr = Some(addr);
                        false
                    }
                    Piece::Synthetic(id) => {
                        self.locations[id as usize] = loc;
                        id == ChunkId::DelayPdata
                    }
                };
                if pdata && loc.size > 0 {
                    if self.pdata.size == 0 {
                        self.pdata = loc;
                    } else {
                        if add(self.pdata.addr.rva, self.pdata.size) != addr.rva {
                            fatal!("non-contiguous .pdata records");
                        }
                        self.pdata.size = add(self.pdata.size, loc.size);
                    }
                }
            }
            self.file_size = add(self.file_size, out.hdr.size.get());
            self.image_size =
                align_to(add(self.image_size, out.hdr.virtual_size.get()), ctx.args.section_align);
        }
        // ICF points every loser directly at its representative.
        let replacements: Vec<_> = ctx
            .files
            .par_iter()
            .enumerate()
            .flat_map_iter(|(i, f)| {
                f.sections.iter().enumerate().filter_map(move |(j, sec)| {
                    Some((SectionId::new(FileId(i as u32), j), sec.replacement?))
                })
            })
            .collect();
        for (from, to) in replacements {
            ctx.section_mut(from).addr = ctx.section(to).addr;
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
    use super::*;

    #[test]
    fn merge_chain_with_implicit_edges() {
        let mut args = Args::default();
        args.directives.merges.push((".rdata".into(), ".bss".into()));
        assert_eq!(output_name(&args, b".xdata"), b".data");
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
