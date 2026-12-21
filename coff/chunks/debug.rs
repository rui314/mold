//! PE debug directory and the CodeView data that refers to the PDB.
//! Type 20 carries the extended DLL characteristics (/cetcompat).
use mold_common::bytes::write_cstr;
use mold_common::endian::write_ul32;
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::output_section::{ChunkId, Layout, Location};
use crate::cmdline::Args;
use crate::coff::{FileRecord, SectionHeader};
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::SectionId;
use crate::pdb::{self, Contribution, Module, Pdb, Public};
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
        // The GUID is filled in once the rest of the image has been written.
        write_ul32(&mut buf[offset + 20..], 1);
        write_cstr(&mut buf[offset + 24..], path.as_bytes());
    }
}

/// Use the contents of the image and the selected objects for the PDB
/// signature. Changes to source lines alone may leave the code unchanged.
pub fn set_guid<E: Target>(ctx: &Context<E>, layout: &Layout, image: &mut [u8]) -> [u8; 16] {
    let _t = ctx.timers.start("pdb_guid");
    let mut h = blake3::Hasher::new();
    let hashes: Vec<_> = image.par_chunks(4 << 20).map(blake3::hash).collect();
    for hash in hashes {
        h.update(hash.as_bytes());
    }
    let objects: Vec<_> = ctx
        .files
        .par_iter()
        .filter(|f| f.alive && f.object().is_some())
        .map(|f| blake3::hash(f.input.data))
        .collect();
    for hash in objects {
        h.update(hash.as_bytes());
    }
    let guid: [u8; 16] = h.finalize().as_bytes()[..16].try_into().unwrap();
    let off = layout.location(ChunkId::Debug).file_offset
        + directory_size(&ctx.args)
        + 4 * u32::from(ctx.args.cet_compat)
        + 4;
    image[off as usize..][..16].copy_from_slice(&guid);
    guid
}

// A PDB module represents an object file, including a member extracted
// from a library. Most of its metadata can be read directly from the
// object. The .debug$S sections contain addresses needing relocation.
// Keep their section IDs here so we can relocate them one object at a time.
fn module(id: FileId, file: &InputFile) -> (Module<'static>, Vec<SectionId>) {
    let mut symbols = Vec::new();
    let mut module = Module {
        name: file.input.name,
        archive: file.input.archive,
        types: None,
        contributions: Vec::new(),
    };
    for (i, sec) in file.sections.iter().enumerate() {
        if sec.discarded || !sec.is_live() {
            continue;
        }
        if sec.name == b".debug$S" {
            symbols.push(SectionId::new(id, i));
        } else if matches!(sec.name, b".debug$T" | b".debug$P") {
            module.types = Some(sec.data);
        } else if sec.is_output()
            && sec.size() != 0
            && let Some(addr) = sec.addr
        {
            module.contributions.push(Contribution {
                section: addr.section,
                offset: addr.offset,
                size: sec.size(),
                characteristics: sec.flags(),
            });
        }
    }
    (module, symbols)
}

pub fn write_pdb<E: Target>(ctx: &Context<E>, layout: &Layout, guid: [u8; 16]) {
    let Some(path) = &ctx.args.pdb else { return };
    let _t = ctx.timers.start("write_pdb");
    let mut section_headers =
        Vec::with_capacity(layout.sections.len() * size_of::<SectionHeader>());
    for section in &layout.sections {
        section_headers.extend_from_slice(section.hdr.as_bytes());
    }
    let publics = ctx
        .symbols
        .iter()
        .filter_map(|(_, sym)| {
            let addr = sym.addr?;
            if addr.section == 0 || addr.section == u16::MAX {
                return None;
            }
            let function = match sym.origin {
                Origin::Import(_, thunk) => thunk,
                Origin::Section(id, _) => {
                    ctx.section(id).flags() & crate::coff::IMAGE_SCN_CNT_CODE != 0
                }
                _ => false,
            };
            Some(Public { name: sym.name, section: addr.section, offset: addr.offset, function })
        })
        .collect();
    let (modules, symbols): (Vec<_>, Vec<_>) = ctx
        .files
        .par_iter()
        .enumerate()
        .filter(|(_, f)| f.alive && f.object().is_some())
        .map(|(i, file)| module(FileId(i as u32), file))
        .unzip();

    // The module number is its index among live objects. It differs from
    // a FileId because dead files and import records have been skipped.
    let read_symbols = |i: usize| {
        symbols[i]
            .iter()
            .map(|&id| {
                let mut data = ctx.section(id).data.to_vec();
                crate::writer::relocate(ctx, id, &mut data, true);
                data
            })
            .collect()
    };
    let pdb = Pdb {
        guid,
        machine: E::MACHINE,
        page_size: ctx.args.pdb_page_size,
        source_path: ctx.args.pdb_source_path.as_deref(),
        section_headers: &section_headers,
        natvis: &ctx.args.natvis,
        publics,
        modules,
    };
    pdb::write(path, pdb, read_symbols)
        .unwrap_or_else(|e| mold_common::fatal!("{}: {e}", path.display()));
}
