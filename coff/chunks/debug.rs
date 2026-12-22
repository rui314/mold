//! PE debug directory and the CodeView data that refers to the PDB.
//! Type 20 carries the extended DLL characteristics (/cetcompat).
use mold_common::bytes::write_cstr;
use mold_common::endian::write_ul32;
use mold_common::output_file::OutputFile;
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::output_section::{ChunkId, Layout, Location};
use crate::cmdline::Args;
use crate::coff::{FileRecord, SectionHeader};
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::SectionId;
use crate::pdb::{self, Contribution, Module, Public};
use crate::symbol::Origin;

const ENTRY: u32 = 28;
const CODEVIEW: u32 = 2;
const EX_DLLCHARACTERISTICS: u32 = 20;

pub fn directory_size(args: &Args) -> u32 {
    ENTRY * (u32::from(args.debug) + u32::from(args.cet_compat))
}

pub fn size(args: &Args) -> u32 {
    let cv = args.pdb_alt_path.as_ref().map_or(0, |s| 24 + s.len() as u32 + 1);
    directory_size(args) + 4 * u32::from(args.cet_compat) + cv
}

pub fn write(args: &Args, loc: Location, buf: &mut [u8]) {
    let mut offset = directory_size(args) as usize;
    let mut entry = 0;
    let mut add = |buf: &mut [u8], ty: u32, off: usize, len: u32| {
        let e = &mut buf[entry..];
        write_ul32(&mut e[4..], args.timestamp);
        write_ul32(&mut e[12..], ty);
        write_ul32(&mut e[16..], len);
        write_ul32(&mut e[20..], loc.addr.rva + off as u32);
        write_ul32(&mut e[24..], loc.file_offset + off as u32);
        entry += ENTRY as usize;
    };
    if args.cet_compat {
        add(buf, EX_DLLCHARACTERISTICS, offset, 4);
        write_ul32(&mut buf[offset..], 1);
        offset += 4;
    }
    if let Some(path) = &args.pdb_alt_path {
        add(buf, CODEVIEW, offset, 25 + path.len() as u32);
        buf[offset..offset + 4].copy_from_slice(b"RSDS");
        // Zero the field before hashing the image and PDB together.
        buf[offset + 4..offset + 20].fill(0);
        write_ul32(&mut buf[offset + 20..], 1);
        write_cstr(&mut buf[offset + 24..], path.as_bytes());
    }
}

// A PDB module represents an object file, including a member extracted
// from a library. Most of its metadata can be read directly from the
// object. The .debug$S sections contain addresses needing relocation.
// Keep their section IDs here so we can relocate them one object at a time.
fn module(id: FileId, file: &InputFile) -> Option<(Module<'static>, Vec<SectionId>)> {
    let mut symbols = Vec::new();
    let mut module = Module {
        name: file.input.name,
        archive: file.input.archive,
        types: None,
        contributions: Vec::new(),
    };
    for (i, sec) in file.sections.iter().enumerate() {
        if !sec.is_live() {
            continue;
        }
        if sec.name == b".debug$S" {
            symbols.push(SectionId::new(id, i));
        } else if matches!(sec.name, b".debug$T" | b".debug$P") {
            module.types = Some(sec.data);
        } else if sec.is_output()
            && sec.size != 0
            && let Some(addr) = sec.addr()
        {
            module.contributions.push(Contribution {
                section: addr.section,
                offset: addr.offset,
                size: sec.size,
                characteristics: sec.flags,
            });
        }
    }

    // A compiler can pass the linker a temporary object containing
    // only symbol references, e.g. rustc's symbols.o. Recording its
    // random path would change the PDB and its GUID on every build.
    // Keep type-only objects, including precompiled headers.
    if module.contributions.is_empty() && module.types.is_none() && symbols.is_empty() {
        return None;
    }
    Some((module, symbols))
}

pub fn write_pdb<E: Target>(
    ctx: &Context<E>,
    layout: &Layout,
    image: &mut [u8],
) -> Option<OutputFile> {
    let path = ctx.args.pdb.as_deref()?;
    let timer = ctx.timer("prepare_pdb");
    let inputs = timer.child("pdb_inputs");
    let mut section_headers =
        Vec::with_capacity(layout.sections.len() * size_of::<SectionHeader>());
    for section in &layout.sections {
        section_headers.extend_from_slice(section.hdr.as_bytes());
    }
    let publics = ctx
        .symbols
        .par_iter()
        .filter_map(|sym| {
            let addr = sym.addr?;
            if !addr.has_section() {
                return None;
            }
            let function = match sym.origin {
                Origin::Import(_, thunk) => thunk,
                Origin::Section(id, _) => {
                    ctx.section(id).flags & crate::coff::IMAGE_SCN_CNT_CODE != 0
                }
                _ => false,
            };
            Some(Public { name: sym.name, section: addr.section, offset: addr.offset, function })
        })
        .collect();
    let (modules, symbols): (Vec<_>, Vec<_>) =
        ctx.par_objects().filter_map(|(id, file)| module(id, file)).unzip();
    drop(inputs);

    // The module number is its index among live objects. It differs from
    // a FileId because dead files, import records and empty objects
    // have been skipped.
    let read_symbols = |i: usize| {
        symbols[i]
            .iter()
            .map(|&id| {
                let sec = ctx.section(id);
                let mut data = sec.data.to_vec();
                sec.apply_relocations(ctx, id.file, &mut data);
                data
            })
            .collect()
    };
    let input = pdb::Input {
        machine: E::MACHINE,
        page_size: ctx.args.pdb_page_size,
        source_path: ctx.args.pdb_source_path.as_deref(),
        section_headers: &section_headers,
        natvis: &ctx.args.natvis,
        publics,
        modules,
    };
    let pdb = pdb::build(path, input, read_symbols, &timer)
        .unwrap_or_else(|e| mold_common::fatal!("{}: {e}", path.display()));
    drop(timer);

    let timer = ctx.timer("write_pdb");
    let t = timer.child("open_file");
    let mut output = OutputFile::open(path, pdb.file_size(), 0o666, false, true);
    drop(t);
    // Both mappings remain open while hashing the PE and logical PDB
    // streams. Install their shared GUID before computing the PE checksum.
    let offset = layout.location(ChunkId::Debug).file_offset
        + directory_size(&ctx.args)
        + 4 * u32::from(ctx.args.cet_compat)
        + 4;
    let guid = pdb
        .write(output.buf(), image, &timer)
        .unwrap_or_else(|e| mold_common::fatal!("{}: {e}", path.display()));
    image[offset as usize..][..16].copy_from_slice(&guid);
    Some(output)
}
