//! PE debug directory and the CodeView data that refers to the PDB.
//! Type 20 carries the extended DLL characteristics (/cetcompat).
use std::num::NonZeroU32;

use mold_common::bytes::write_cstr;
use mold_common::endian::write_ul32;
use mold_common::output_file::OutputFile;
use mold_common::parallel::extend_batches;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::headers;
use crate::chunks::{ChunkId, Location};
use crate::cmdline::{Args, BuildId};
use crate::coff::{DebugDirectory, FileRecord, Reloc, U32};
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::{InputSection, SectionId};
use crate::pdb::{self, Contribution, Module, Public};
use crate::symbol::Origin;

const ENTRY_SIZE: u32 = size_of::<DebugDirectory>() as u32;
const CODEVIEW: u32 = 2;
const EX_DLLCHARACTERISTICS: u32 = 20;

// A standalone build ID is a CodeView record with an empty PDB name.
fn codeview_path(args: &Args) -> Option<&str> {
    args.pdb_alt_path.as_deref().or(args.build_id.map(|_| ""))
}

pub fn directory_size(args: &Args) -> u32 {
    ENTRY_SIZE * (u32::from(codeview_path(args).is_some()) + u32::from(args.cet_compat))
}

pub fn size(args: &Args) -> u32 {
    let cv = codeview_path(args).map_or(0, |s| 24 + s.len() as u32 + 1);
    directory_size(args) + 4 * u32::from(args.cet_compat) + cv
}

pub fn write(args: &Args, loc: Location, buf: &mut [u8]) {
    let mut offset = directory_size(args) as usize;
    let mut entry = 0;
    let mut add = |buf: &mut [u8], ty: u32, off: usize, len: u32| {
        DebugDirectory {
            timestamp: U32::new(args.timestamp),
            ty: U32::new(ty),
            size: U32::new(len),
            rva: U32::new(loc.addr.rva + off as u32),
            file_offset: U32::new(loc.file_offset + off as u32),
            ..Default::default()
        }
        .write(&mut buf[entry..]);
        entry += ENTRY_SIZE as usize;
    };
    if args.cet_compat {
        add(buf, EX_DLLCHARACTERISTICS, offset, 4);
        write_ul32(&mut buf[offset..], 1);
        offset += 4;
    }
    if let Some(path) = codeview_path(args) {
        add(buf, CODEVIEW, offset, 25 + path.len() as u32);
        buf[offset..offset + 4].copy_from_slice(b"RSDS");
        // Zero the field before hashing the image and PDB together.
        buf[offset + 4..offset + 20].fill(0);
        write_ul32(&mut buf[offset + 20..], 1);
        write_cstr(&mut buf[offset + 24..], path.as_bytes());
    }
}

fn contribution(sec: &InputSection) -> Option<Contribution> {
    let size = NonZeroU32::new(sec.size)?;
    // Only sections placed in the image have their own address.
    // An ICF duplicate must not contribute its leader's range again.
    let addr = sec.assigned_addr()?;
    Some(Contribution {
        section: addr.section,
        offset: addr.offset,
        size,
        characteristics: sec.flags,
    })
}

// Use the last live type stream. It is often near the end of the object.
fn module(file: &InputFile, ghash: bool) -> Option<Module<'static>> {
    let types =
        file.sections.iter().rfind(|s| matches!(s.name, b".debug$T" | b".debug$P") && s.is_live());

    // A compiler can pass the linker a temporary object containing
    // only symbol references, e.g. rustc's symbols.o. Recording its
    // random path would change the PDB and its GUID on every build.
    let has_data =
        |s: &InputSection| (s.name == b".debug$S" && s.is_live()) || contribution(s).is_some();
    if types.is_none() && !file.sections.iter().any(has_data) {
        return None;
    }
    let hashes = if ghash && types.is_some_and(|s| s.name == b".debug$T") {
        file.sections.iter().rfind(|s| s.name == b".debug$H" && s.is_live())
    } else {
        None
    };
    Some(Module {
        name: file.input.name,
        archive: file.input.archive_name(),
        types: types.map(|s| s.data(file)),
        hashes: hashes.map(|s| s.data(file)),
        symbols: Vec::new(),
        contributions: Vec::new(),
    })
}

fn collect_symbols(module: &mut Module<'_>, id: FileId, file: &InputFile) {
    for (i, sec) in file.sections.iter().enumerate() {
        if sec.name == b".debug$S" && sec.is_live() {
            module.symbols.push(pdb::DebugSection::new(
                SectionId::new(id, i),
                sec.data(file),
                sec.relocs(file),
            ));
        } else if let Some(c) = contribution(sec) {
            module.contributions.push(c);
        }
    }
}

fn publics<E: Target>(ctx: &Context<E>) -> Vec<Public<'static>> {
    let batches = ctx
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
        .collect_vec_list();
    let mut symbols = Vec::new();
    extend_batches(&mut symbols, batches);
    symbols
}

pub fn write_build_id<E: Target>(ctx: &Context<E>, image: &mut [u8]) -> Option<OutputFile> {
    let guid = match ctx.args.build_id {
        Some(BuildId::Guid(id)) => Some(id),
        _ => None,
    };
    let (guid, file) = if let Some(path) = &ctx.args.pdb {
        let (guid, file) = write_pdb(ctx, path, image, guid);
        (guid, Some(file))
    } else {
        ctx.args.build_id?;
        (guid.unwrap_or_else(|| pdb::compute_guid(image, &[], 0)), None)
    };

    let offset = ctx.chunk_location(ChunkId::Debug).file_offset
        + directory_size(&ctx.args)
        + 4 * u32::from(ctx.args.cet_compat)
        + 4;
    image[offset as usize..][..16].copy_from_slice(&guid);
    file
}

fn write_pdb<E: Target>(
    ctx: &Context<E>,
    path: &std::path::Path,
    image: &[u8],
    guid: Option<[u8; 16]>,
) -> ([u8; 16], OutputFile) {
    let timer = ctx.timer("prepare_pdb");
    let inputs = timer.child("pdb_inputs");
    let (ids, modules): (Vec<_>, Vec<_>) = ctx
        .par_objects()
        .filter_map(|(id, file)| module(file, ctx.args.debug_ghash).map(|m| (id, m)))
        .unzip();
    drop(inputs);

    let relocate = |id: SectionId, rel: &Reloc, dst: &mut [u8]| {
        if rel.ty.get() != 0 {
            ctx.section(id).apply_relocation(ctx, id.file, Address::default(), rel, dst);
        }
    };
    let input = pdb::Input {
        machine: E::MACHINE,
        page_size: ctx.args.pdb_page_size,
        source_path: ctx.args.pdb_source_path.as_deref(),
        section_headers: headers::section_headers(image, ctx.output_sections.len()),
        natvis: &ctx.args.natvis,
        modules,
    };
    let collect = |modules: &mut [Module<'_>]| {
        modules.par_iter_mut().zip_eq(ids).for_each(|(m, id)| {
            collect_symbols(m, id, &ctx.files[id.index()]);
        });
        publics(ctx)
    };
    let pdb = pdb::build(path, input, collect, &relocate, &timer)
        .unwrap_or_else(|e| mold_common::fatal!("{}: {e}", path.display()));
    drop(timer);

    let timer = ctx.timer("write_pdb");
    let t = timer.child("open_file");
    let mut output = OutputFile::open(path, pdb.file_size(), 0o666, false, true);
    drop(t);
    let guid = pdb
        .write(output.buf(), image, guid, &timer)
        .unwrap_or_else(|e| mold_common::fatal!("{}: {e}", path.display()));
    (guid, output)
}
