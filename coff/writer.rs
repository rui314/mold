//! PE layout and output.
//!
//! An output section contains contributions from input objects and tables
//! synthesized by the linker. For example, .rdata normally contains string
//! literals, the import tables and the PE debug directory. The loader
//! finds the tables through the data directories in the PE header, so it
//! doesn't matter which output section they end up in.
//!
//! Most tables have a known size before layout. Reserve space alongside
//! ordinary input sections, assign RVAs to all the pieces, then write
//! and relocate each piece directly in its final position in the image.
//! The base relocation table is an exception. It groups relocations by
//! page, so we can only compute its size once we know their RVAs. Put
//! .reloc last so adding it cannot move any other section.

use std::io::{BufWriter, Write};

use mold_common::bytes::display;
use mold_common::output_file::{OutputFile, split_ranges};
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::ChunkId;
use crate::chunks::guard::GuardTables;
use crate::chunks::imports::Imports;
use crate::chunks::{debug, headers};
use crate::cmdline::Args;
use crate::coff::IMAGE_SCN_CNT_CODE;
use crate::context::Context;
use crate::exports::Exports;
use crate::input_files::FileKind;
use crate::symbol::Origin;

pub fn exports<E: Target>(args: &Args) -> Exports {
    let mut dll = args.module_name.clone().unwrap_or_else(|| {
        args.output.file_name().unwrap_or_default().to_string_lossy().into_owned()
    });
    if !dll.contains('.') {
        dll.push_str(if args.dll { ".dll" } else { ".exe" });
    }
    Exports::new(
        dll.as_bytes(),
        &args.directives.exports,
        args.timestamp,
        E::MACHINE,
        E::ADDR32NB_RELOCATION,
    )
    .unwrap_or_else(|e| fatal!("{e}"))
}

fn write_import_library(args: &Args, exports: &Exports) {
    if args.no_implib || !args.dll && exports.size() == 0 {
        return;
    }
    let path = args.implib.clone().unwrap_or_else(|| args.output.with_extension("lib"));
    exports.write_implib(&path).unwrap_or_else(|e| fatal!("{}: {e}", path.display()));
}

pub fn create_synthetic_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("create_synthetic_sections");
    (ctx.imports, ctx.delay_imports) = Imports::collect(ctx);
    if ctx.args.auto_import {
        ctx.pseudo_relocs = crate::mingw::collect_pseudo_relocs(ctx);
    }
    ctx.guard = GuardTables::collect(ctx);
    ctx.exports = exports::<E>(&ctx.args);

    let args = &ctx.args;
    let resources = &mut ctx.resources;
    for file in ctx.files.iter().filter(|f| f.alive) {
        let result = match file.kind {
            FileKind::Resource => resources.parse(file.input.data, &file.input.to_string()),
            FileKind::ResourceObject(obj) => {
                resources.parse_coff(&obj, &file.input.to_string(), E::ADDR32NB_RELOCATION)
            }
            _ => continue,
        };
        result.unwrap_or_else(|e| fatal!("{}: {e}", file.input));
    }
    resources
        .add_manifest(args, &args.directives.manifest_dependencies)
        .unwrap_or_else(|e| fatal!("{e}"));
}

pub fn assign_symbol_addresses<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("symbol_addresses");
    let files = &ctx.files;
    let chunks = &ctx.chunk_locations;
    ctx.symbols.update(|sym| {
        sym.addr = match sym.origin {
            Origin::Section(id, off) => id.addr(files).map(|a| a.plus(off)),
            Origin::Absolute(v) => Some(Address::absolute(v)),
            Origin::Chunk(id) => Some(chunks[id as usize].addr),
            Origin::ChunkEnd(id) => {
                let loc = chunks[id as usize];
                Some(loc.addr.plus(loc.size))
            }
            // The image base is relocatable, but outside the sections.
            Origin::ImageBase => Some(Address { rva: 0, offset: 0, section: u16::MAX }),
            _ => None,
        }
    });
    let local_iat = ctx.chunk_location(ChunkId::LocalIat).addr;
    for (i, &(id, _)) in ctx.local_imports.iter().enumerate() {
        ctx.symbols[id].addr = Some(local_iat.plus(i as u32 * 8));
    }
    let copies = ctx.chunk_location(ChunkId::AutoImportCopies).addr;
    for (i, &(id, _)) in ctx.auto_import_copies.iter().enumerate() {
        ctx.symbols[id].addr = Some(copies.plus(i as u32 * 8));
    }
    let idata = ctx.chunk_location(ChunkId::Imports).addr;
    let thunks = ctx.chunk_location(ChunkId::Thunks).addr;
    ctx.imports.assign_addresses::<E>(&mut ctx.symbols, idata, thunks);
    let iat = ctx.chunk_location(ChunkId::DelayIat).addr;
    let thunks = ctx.chunk_location(ChunkId::DelayThunks).addr;
    ctx.delay_imports.assign_addresses::<E>(&mut ctx.symbols, iat, thunks);
    GuardTables::finalize(ctx);
}

fn write_sections<E: Target>(ctx: &Context<E>, image: &mut [u8]) {
    let _t = ctx.timer("copy_chunks");
    let ranges: Vec<_> = ctx
        .output_sections
        .iter()
        .map(|s| {
            let start = s.hdr.data_offset.get() as u64;
            start..start + u64::from(s.hdr.size.get())
        })
        .collect();
    let sections = split_ranges(image, &ranges);
    ctx.output_sections.par_iter().zip(sections).for_each(|(out, bytes)| out.write_to(ctx, bytes));
}

fn write_map<E: Target>(ctx: &Context<E>) -> std::io::Result<()> {
    let Some(path) = &ctx.args.map else { return Ok(()) };
    let mut out = BufWriter::new(std::fs::File::create(path)?);
    writeln!(
        out,
        " {}\n\n Preferred load address is {:016x}\n",
        ctx.args.output.display(),
        ctx.image_base
    )?;
    writeln!(out, " Start         Length     Name                   Class")?;
    for (i, sec) in ctx.output_sections.iter().enumerate() {
        let class =
            if sec.hdr.characteristics.get() & IMAGE_SCN_CNT_CODE != 0 { "CODE" } else { "DATA" };
        writeln!(
            out,
            " {:04x}:00000000 {:08x}H {:22} {class}",
            i + 1,
            sec.hdr.virtual_size.get(),
            display(&sec.name)
        )?;
    }
    writeln!(
        out,
        "\n  Address         Publics by Value              Rva+Base             Lib:Object\n"
    )?;
    let mut syms: Vec<_> = ctx
        .symbols
        .par_iter()
        .filter_map(|s| {
            let addr = s.addr?;
            let def = s.owner()?;
            (addr.section != 0).then_some((addr.rva, s.name, def.file, addr))
        })
        .collect();
    syms.par_sort_unstable_by_key(|v| (v.0, v.1));
    for (rva, name, file, addr) in syms {
        writeln!(
            out,
            " {:04x}:{:08x}       {:26} {:016x}     {}",
            addr.section,
            addr.offset,
            display(name),
            ctx.image_base + u64::from(rva),
            ctx.files[file.index()].input
        )?;
    }
    out.flush()
}

pub fn write<E: Target>(ctx: &mut Context<E>) {
    let t_open = ctx.timer("open_file");
    let names = headers::string_table(ctx);
    let size = u64::from(ctx.file_size) + names.len() as u64;
    let mut file = OutputFile::open(&ctx.args.output, size, 0o777, false, true);
    drop(t_open);

    let t_copy = ctx.timer("copy");
    let bytes = file.buf();
    write_sections(ctx, bytes);
    headers::write(ctx, bytes, &names);
    error::checkpoint();
    drop(t_copy);

    // Only the section headers are needed for the PDB and map file.
    for section in &mut ctx.output_sections {
        section.members = Vec::new();
    }

    let pdb = debug::write_build_id(ctx, bytes);
    // /WX can turn a PDB warning into an error. Check before replacing
    // either the image or its matching PDB.
    error::checkpoint();
    if ctx.args.checksum {
        let _t = ctx.timer("checksum");
        headers::write_checksum(bytes);
    }

    let t_close = ctx.timer("close_file");
    file.close();
    drop(t_close);

    write_import_library(&ctx.args, &ctx.exports);
    if let Some(path) = &ctx.args.output_def {
        ctx.exports.write_def(ctx, path).unwrap_or_else(|e| fatal!("{}: {e}", path.display()));
    }
    if let Some(pdb) = pdb {
        let _t = ctx.timer("close_pdb");
        pdb.close();
    }
    write_map(ctx).unwrap_or_else(|e| fatal!("cannot write map file: {e}"));
}
