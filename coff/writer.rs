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
use crate::coff::{IMAGE_REL_AMD64_ADDR64, IMAGE_SCN_CNT_CODE};
use crate::context::Context;
use crate::exports::Exports;
use crate::input_files::{FileId, FileKind};
use crate::input_sections::SectionId;
use crate::symbol::{Origin, SymbolId};

pub fn exports(args: &Args) -> Exports {
    let mut dll = args.module_name.clone().unwrap_or_else(|| {
        args.output.file_name().unwrap_or_default().to_string_lossy().into_owned()
    });
    if !dll.contains('.') {
        dll.push_str(if args.dll { ".dll" } else { ".exe" });
    }
    Exports::new(dll.as_bytes(), &args.directives.exports, args.timestamp)
        .unwrap_or_else(|e| fatal!("{e}"))
}

fn write_import_library(args: &Args, exports: &Exports) {
    if args.no_implib || !args.dll && exports.size() == 0 {
        return;
    }
    let path = args.implib.clone().unwrap_or_else(|| args.output.with_extension("lib"));
    exports.write_implib(&path).unwrap_or_else(|e| fatal!("{}: {e}", path.display()));
}

/// Find the slots a runtime pseudo-relocation must patch: ADDR64
/// relocations against a plain name that resolved through an
/// auto-import alias to a data import's IAT slot. The slot then
/// statically holds the slot's own address; the MinGW startup
/// relocator rewrites it to the imported object's address.
fn collect_pseudo_relocs<E: Target>(ctx: &Context<E>) -> Vec<(SectionId, u32, SymbolId)> {
    if !ctx.args.mingw || !ctx.args.enable_runtime_pseudo_reloc {
        return Vec::new();
    }
    let mut items = Vec::new();
    for (index, file) in ctx.files.iter().enumerate() {
        if !file.alive {
            continue;
        }
        for (j, sec) in file.sections.iter().enumerate() {
            if !sec.is_output() {
                continue;
            }
            for rel in sec.relocs(file) {
                if rel.ty.get() != IMAGE_REL_AMD64_ADDR64 {
                    continue;
                }
                let Some(&target) = file.symbols.get(rel.symbol.get() as usize) else {
                    continue;
                };
                if !target.is_global() {
                    continue;
                }
                if let Origin::Alias(imp) = ctx.symbols[target].origin {
                    let imp = ctx.canonical(imp);
                    if matches!(ctx.symbols[imp].origin, Origin::Import(_, false)) {
                        items.push((
                            SectionId::new(FileId(index as u32), j),
                            rel.offset.get(),
                            imp,
                        ));
                    }
                }
            }
        }
    }
    items
}

/// Collect the .ctors/.dtors contributions into the layout GNU
/// ld's script builds for __CTOR_LIST__/__DTOR_LIST__: the plain
/// sections first, then the prioritized ones sorted by name (the
/// priorities are zero-padded, so name order is numeric order).
/// The collected sections are removed from the ordinary output
/// and copied into the CtorList chunk instead.
fn collect_ctor_lists<E: Target>(ctx: &mut Context<E>) {
    fn rank(name: &[u8], plain: &[u8], short: &[u8], prefix: &[u8]) -> Option<(u8, Vec<u8>)> {
        if name == plain {
            Some((0, Vec::new()))
        } else if name == short {
            Some((1, Vec::new()))
        } else if name.starts_with(prefix) {
            Some((2, name.to_vec()))
        } else {
            None
        }
    }
    let mut ctors: Vec<(u8, Vec<u8>, usize, SectionId)> = Vec::new();
    let mut dtors: Vec<(u8, Vec<u8>, usize, SectionId)> = Vec::new();
    let mut seq = 0;
    for (i, file) in ctx.files.iter().enumerate() {
        if !file.alive {
            continue;
        }
        for (j, sec) in file.sections.iter().enumerate() {
            if !sec.is_output() {
                continue;
            }
            let id = SectionId::new(FileId(i as u32), j);
            if let Some((r, name)) = rank(sec.name, b".ctors", b".ctor", b".ctors.") {
                ctors.push((r, name, seq, id));
            } else if let Some((r, name)) = rank(sec.name, b".dtors", b".dtor", b".dtors.") {
                dtors.push((r, name, seq, id));
            }
            seq += 1;
        }
    }
    let finish = |mut v: Vec<(u8, Vec<u8>, usize, SectionId)>| {
        v.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        v.into_iter().map(|(_, _, _, id)| id).collect::<Vec<_>>()
    };
    ctx.ctor_sections = finish(ctors);
    ctx.dtor_sections = finish(dtors);
    for &id in ctx.ctor_sections.iter().chain(&ctx.dtor_sections) {
        ctx.files[id.file.index()].sections[id.index as usize]
            .live
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
    ctx.ctor_list = ctx.symbols.lookup(b"__CTOR_LIST__");
    ctx.dtor_list = ctx.symbols.lookup(b"__DTOR_LIST__");
}

pub fn create_synthetic_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("create_synthetic_sections");
    ctx.pseudo_relocs = collect_pseudo_relocs(ctx);
    if ctx.args.mingw {
        ctx.pseudo_reloc_list = ctx.symbols.lookup(b"__RUNTIME_PSEUDO_RELOC_LIST__");
        ctx.pseudo_reloc_list_end = ctx.symbols.lookup(b"__RUNTIME_PSEUDO_RELOC_LIST_END__");
        collect_ctor_lists(ctx);
    }
    (ctx.imports, ctx.delay_imports) = Imports::collect(ctx);
    ctx.guard = GuardTables::collect(ctx);
    ctx.exports = exports(&ctx.args);

    let args = &ctx.args;
    let resources = &mut ctx.resources;
    for file in ctx.files.iter().filter(|f| f.alive) {
        let result = match file.kind {
            FileKind::Resource => resources.parse(file.input.data, &file.input.to_string()),
            FileKind::ResourceObject(obj) => resources.parse_coff(&obj, &file.input.to_string()),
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
    ctx.symbols.update(|sym| {
        sym.addr = match sym.origin {
            Origin::Section(id, off) => id.addr(files).map(|a| a.plus(off)),
            Origin::Absolute(v) => Some(Address::absolute(v)),
            // The image base is relocatable, but outside the sections.
            Origin::ImageBase => Some(Address { rva: 0, offset: 0, section: u16::MAX }),
            _ => None,
        }
    });
    let local_iat = ctx.chunk_location(ChunkId::LocalIat).addr;
    for (i, &(id, _)) in ctx.local_imports.iter().enumerate() {
        ctx.symbols[id].addr = Some(local_iat.plus(i as u32 * 8));
    }
    let idata = ctx.chunk_location(ChunkId::Imports).addr;
    let thunks = ctx.chunk_location(ChunkId::Thunks).addr;
    ctx.imports.assign_addresses::<E>(&mut ctx.symbols, idata, thunks);
    let iat = ctx.chunk_location(ChunkId::DelayIat).addr;
    let thunks = ctx.chunk_location(ChunkId::DelayThunks).addr;
    ctx.delay_imports.assign_addresses::<E>(&mut ctx.symbols, iat, thunks);
    if ctx.args.mingw {
        // GNU ld's script defines the pseudo-reloc list bounds
        // around the items it synthesized, overriding the dummy
        // definitions in pseudo-reloc-list.o. With no items, both
        // bounds are the end of .rdata so the startup relocator
        // sees an empty list.
        let loc = ctx.chunk_location(ChunkId::PseudoReloc);
        let (start, end) = if loc.size != 0 {
            (
                loc.addr,
                Address {
                    rva: loc.addr.rva + loc.size,
                    section: loc.addr.section,
                    offset: loc.addr.offset + loc.size,
                },
            )
        } else if let Some(i) = ctx.output_sections.iter().position(|s| s.name == b".rdata") {
            let sec = &ctx.output_sections[i];
            let addr = Address {
                rva: sec.hdr.virtual_address.get() + sec.hdr.virtual_size.get(),
                section: i as u16 + 1,
                offset: sec.hdr.virtual_size.get(),
            };
            (addr, addr)
        } else {
            let addr = Address { rva: 0, section: u16::MAX, offset: 0 };
            (addr, addr)
        };
        if let Some(id) = ctx.pseudo_reloc_list {
            ctx.symbols[id].addr = Some(start);
        }
        if let Some(id) = ctx.pseudo_reloc_list_end {
            ctx.symbols[id].addr = Some(end);
        }
        // __CTOR_LIST__/__DTOR_LIST__ bound the merged lists in
        // the CtorList chunk, overriding the placeholder
        // definitions in libgcc's _ctors.o.
        let loc = ctx.chunk_location(ChunkId::CtorList);
        if loc.size != 0 {
            if let Some(id) = ctx.ctor_list {
                ctx.symbols[id].addr = Some(loc.addr);
            }
            if let Some(id) = ctx.dtor_list {
                let off =
                    8 + ctx.ctor_sections.iter().map(|&s| ctx.section(s).size).sum::<u32>() + 8;
                ctx.symbols[id].addr = Some(Address {
                    rva: loc.addr.rva + off,
                    section: loc.addr.section,
                    offset: loc.addr.offset + off,
                });
            }
        }
    }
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
    let mut file = OutputFile::open(&ctx.args.output, u64::from(ctx.file_size), 0o777, false, true);
    drop(t_open);

    let t_copy = ctx.timer("copy");
    let bytes = file.buf();
    write_sections(ctx, bytes);
    headers::write(ctx, bytes);
    error::checkpoint();
    drop(t_copy);

    // Only the section headers are needed for the PDB and map file.
    for section in &mut ctx.output_sections {
        section.members = Vec::new();
    }

    let pdb = debug::write_pdb(ctx, bytes);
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
        ctx.exports.write_def(path).unwrap_or_else(|err| fatal!("{}: {err}", path.display()));
    }
    if let Some(pdb) = pdb {
        let _t = ctx.timer("close_pdb");
        pdb.close();
    }
    write_map(ctx).unwrap_or_else(|e| fatal!("cannot write map file: {e}"));
}
