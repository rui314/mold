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
use std::sync::atomic::Ordering::Relaxed;

use mold_common::bytes::display;
use mold_common::endian::{read_ul32, write_ul32, write_ul64};
use mold_common::output_file::OutputFile;
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::delay_imports::{DelayImports, DelayRvas};
use crate::chunks::guard::GuardTables;
use crate::chunks::headers::{self, Headers};
use crate::chunks::imports::Imports;
use crate::chunks::output_section::{CODE, ChunkId, DATA, Layout, Member, Piece, RDATA};
use crate::chunks::{debug, reloc};
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::exports::Exports;
use crate::input_files::FileKind;
use crate::input_sections::SectionId;
use crate::resources::Resources;
use crate::symbol::Origin;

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

/// Synthetic sections and their output locations. All members are owned
/// by this link. References from input files use symbol and section IDs.
struct Image {
    layout: Layout,
    imports: Imports,
    delay: DelayImports,
    delayed: Vec<bool>,
    exports: Exports,
    guard: GuardTables,
    resources: Resources,
    relocs: Vec<u8>,
}

impl Image {
    fn new<E: Target>(ctx: &mut Context<E>) -> Self {
        let _t = ctx.timers.start("create_chunks");
        // A short import member can define both f and __imp_f. Section GC
        // can eliminate references to either name independently. Only a
        // reference to f itself needs a code thunk in addition to the slot.
        let mut regular = vec![];
        let mut table_symbols = vec![];
        let mut delays = vec![];
        let mut delayed = vec![false; ctx.files.len()];
        for (i, file) in ctx.files.iter().enumerate().filter(|(_, f)| f.alive) {
            if !file.is_import_member() {
                continue;
            }
            let mut used = false;
            let mut thunk = false;
            for g in &file.globals {
                let sym = &ctx.symbols[g.id];
                if let Origin::Import(id, code) = sym.origin
                    && id.index() == i
                    && (!ctx.args.gc || sym.referenced.load(Relaxed))
                {
                    used = true;
                    thunk |= code;
                }
            }
            if !used {
                continue;
            }
            match file.kind {
                FileKind::ImportTable(_, symbol) => table_symbols.push((i as u32, symbol)),
                FileKind::Import(imp) if file.is_delayed(&ctx.args) => {
                    delayed[i] = true;
                    delays.push((i as u32, imp, thunk));
                }
                FileKind::Import(imp) => regular.push((i as u32, imp, thunk)),
                _ => unreachable!(),
            }
        }
        let mut imports = Imports::new(&regular, &table_symbols);
        let mut delay = DelayImports::new(&delays, ctx.args.delay_unload);
        if ctx.args.guard_cf {
            imports.align_thunks();
            delay.align_thunks();
        }

        let guard = GuardTables::collect(ctx);
        ctx.symbols.release_input_symbols(&mut ctx.files);
        let args = &ctx.args;
        let exports = exports(args);
        let mut resources = Resources::default();
        for file in ctx.files.iter().filter(|f| f.alive) {
            let result = match file.kind {
                FileKind::Resource => resources.parse(file.input.data, &file.input.to_string()),
                FileKind::ResourceObject(obj) => {
                    resources.parse_coff(&obj, &file.input.to_string())
                }
                _ => continue,
            };
            result.unwrap_or_else(|e| fatal!("{}: {e}", file.input));
        }
        resources
            .add_manifest(args, &args.directives.manifest_dependencies)
            .unwrap_or_else(|e| fatal!("{e}"));

        use ChunkId as C;
        let mut layout = Layout::new(ctx);
        layout.add_chunk(C::Imports, b".idata", imports.size(), 8, RDATA);
        layout.add_chunk(C::Thunks, b".text", imports.thunk_size::<E>(), 16, CODE);
        layout.add_chunk(C::Delay, b".didat", delay.size(), 8, RDATA);
        layout.add_chunk(C::DelayIat, b".data", delay.data_size(), 8, DATA);
        layout.add_chunk(C::DelayThunks, b".text", delay.thunk_size::<E>(), 16, CODE);
        layout.add_chunk(C::DelayPdata, b".pdata", delay.pdata_size(), 4, RDATA);
        layout.add_chunk(C::Exports, b".edata", exports.size(), 4, RDATA);
        layout.add_chunk(C::Guard, b".rdata", guard.size(), 4, RDATA);
        layout.add_chunk(C::Debug, b".rdata", debug::size(args), 4, RDATA);
        layout.add_chunk(C::Resources, b".rsrc", resources.size(), 8, RDATA);
        Self { layout, imports, delay, delayed, exports, guard, resources, relocs: Vec::new() }
    }

    fn delay_rvas<E: Target>(&self, ctx: &Context<E>) -> DelayRvas {
        DelayRvas {
            ro: self.layout.location(ChunkId::Delay).addr.rva,
            data: self.layout.location(ChunkId::DelayIat).addr.rva,
            text: self.layout.location(ChunkId::DelayThunks).addr.rva,
            helper: ctx.delay_helper.and_then(|id| ctx.symbol_addr(id)).map_or(0, |a| a.rva),
            image_base: ctx.image_base,
        }
    }

    fn assign_addresses<E: Target>(&mut self, ctx: &mut Context<E>) {
        self.layout.assign_addresses(ctx);
        let _t = ctx.timers.start("symbol_addresses");
        let base = |id| self.layout.location(id).addr;
        let files = &ctx.files;
        ctx.symbols.update(|sym| {
            sym.addr = match sym.origin {
                Origin::Section(id, off) => {
                    files[id.file.index()].sections[id.index as usize].addr.map(|a| a.plus(off))
                }
                Origin::Absolute(v) => Some(Address::absolute(v)),
                // The image base is relocatable, but outside the sections.
                Origin::ImageBase => Some(Address { rva: 0, offset: 0, section: u16::MAX }),
                Origin::Import(id, thunk) => {
                    if ctx.args.gc && !sym.referenced.load(Relaxed) {
                        return;
                    }
                    if self.delayed[id.index()] {
                        let addr =
                            base(if thunk { ChunkId::DelayThunks } else { ChunkId::DelayIat });
                        Some(addr.plus(self.delay.address::<E>(id.0, thunk)))
                    } else {
                        let addr = base(if thunk { ChunkId::Thunks } else { ChunkId::Imports });
                        Some(addr.plus(self.imports.address::<E>(id.0, thunk)))
                    }
                }
                Origin::LocalImport(_) | Origin::Common(_) => sym.addr,
                _ => None,
            }
        });
        self.guard.finalize(ctx, base(ChunkId::Guard), &self.delay, base(ChunkId::DelayThunks).rva);
        self.relocs = reloc::collect(ctx, &self.layout, &self.delay);
        self.layout.add_relocs(
            &ctx.args,
            self.relocs
                .len()
                .try_into()
                .unwrap_or_else(|_| fatal!("base relocation table too large")),
        );
    }

    fn write_piece<E: Target>(&self, ctx: &Context<E>, piece: Piece, buf: &mut [u8]) {
        use ChunkId as C;
        let id = match piece {
            Piece::Input(id) => {
                let sec = ctx.section(id);
                if !sec.data.is_empty() {
                    buf.copy_from_slice(sec.data);
                }
                relocate(ctx, id, buf, false);
                return;
            }
            Piece::Common(_) => return,
            Piece::LocalImport(id) => {
                let Origin::LocalImport(target) = ctx.symbols[id].origin else { unreachable!() };
                let addr = ctx.symbol_addr(target).unwrap();
                write_ul64(buf, ctx.image_base + u64::from(addr.rva));
                return;
            }
            Piece::Synthetic(id) => id,
        };
        let loc = self.layout.location(id);
        let rva = loc.addr.rva;
        match id {
            C::Imports => self.imports.write(buf, rva),
            C::Thunks => {
                self.imports.write_thunks::<E>(buf, rva, self.layout.location(C::Imports).addr.rva)
            }
            C::Delay => self.delay.write(buf, self.delay_rvas(ctx)),
            C::DelayIat => self.delay.write_data::<E>(buf, self.delay_rvas(ctx)),
            C::DelayThunks => self.delay.write_thunks::<E>(buf, self.delay_rvas(ctx)),
            C::DelayPdata => self.delay.write_pdata::<E>(buf, self.delay_rvas(ctx)),
            C::Exports => self
                .exports
                .write(buf, rva, |name| ctx.lookup_addr(name).map(|a| a.rva))
                .unwrap_or_else(|e| fatal!("{e}")),
            C::Guard => self.guard.write(buf),
            C::Debug => debug::write(&ctx.args, loc, buf),
            C::Resources => self.resources.write(buf, rva),
            C::Reloc => buf.copy_from_slice(&self.relocs),
        }
    }

    /// Split at member boundaries. Each task owns a disjoint range of
    /// the output and applies its relocations immediately after copying.
    fn write_members<E: Target>(
        &self,
        ctx: &Context<E>,
        members: &[Member],
        start: u32,
        bytes: &mut [u8],
    ) {
        if members.len() > 256 || members.len() > 1 && bytes.len() > (256 << 10) {
            let i = members.len() / 2;
            let split = members[i].offset;
            let (a, b) = bytes.split_at_mut((split - start) as usize);
            rayon::join(
                || self.write_members(ctx, &members[..i], start, a),
                || self.write_members(ctx, &members[i..], split, b),
            );
            return;
        }
        for (i, m) in members.iter().enumerate() {
            let from = (m.offset - start) as usize;
            let end = from + m.size as usize;
            if m.size != 0 {
                self.write_piece(ctx, m.piece, &mut bytes[from..end]);
            }
            // Only fill alignment gaps after code. /merge may put data
            // with implicitly zero fields in the same section as code.
            if m.code {
                let next = members.get(i + 1).map_or(bytes.len(), |m| (m.offset - start) as usize);
                bytes[end..next].fill(E::PADDING);
            }
        }
    }

    fn write_sections<E: Target>(&self, ctx: &Context<E>, image: &mut [u8]) {
        let _t = ctx.timers.start("copy_chunks");
        let ranges: Vec<_> = self
            .layout
            .sections
            .iter()
            .map(|s| {
                let start = s.hdr.data_offset.get() as u64;
                start..start + u64::from(s.hdr.size.get())
            })
            .collect();
        let sections = mold_common::output_file::split_ranges(image, &ranges);
        self.layout.sections.par_iter().zip(sections).for_each(|(out, bytes)| {
            if bytes.is_empty() {
                return;
            }
            // BSS can start inside the file-aligned padding after code.
            // Leave those bytes zero. A zero-length marker preceding BSS
            // may itself be aligned past the last byte in the file.
            let n = out.members.partition_point(|m| !m.uninitialized);
            let end =
                out.members.get(n).map_or(bytes.len(), |m| (m.offset as usize).min(bytes.len()));
            if let Some(last) = out.members[..n].iter().rposition(|m| m.size != 0) {
                self.write_members(ctx, &out.members[..=last], 0, &mut bytes[..end]);
            }
        });
    }

    fn write_headers<E: Target>(&self, ctx: &Context<E>, image: &mut [u8]) {
        let layout = &self.layout;
        let mut dirs = [(0, 0); 16];
        // Directories can cover just part of a chunk. In particular
        // the import directory and IAT are both in the imports chunk,
        // and the debug directory precedes its variable-length records.
        let mut directory = |idx: usize, chunk: ChunkId, sub: Option<(u32, u32)>| {
            let loc = layout.location(chunk);
            let (off, len) = sub.unwrap_or((0, loc.size));
            if len != 0 {
                dirs[idx] = (loc.addr.rva + off, len);
            }
        };
        directory(IMAGE_DIRECTORY_ENTRY_EXPORT, ChunkId::Exports, None);
        directory(IMAGE_DIRECTORY_ENTRY_IMPORT, ChunkId::Imports, Some(self.imports.directory()));
        directory(IMAGE_DIRECTORY_ENTRY_RESOURCE, ChunkId::Resources, None);
        directory(IMAGE_DIRECTORY_ENTRY_BASERELOC, ChunkId::Reloc, None);
        directory(
            IMAGE_DIRECTORY_ENTRY_DEBUG,
            ChunkId::Debug,
            Some((0, debug::directory_size(&ctx.args))),
        );
        directory(IMAGE_DIRECTORY_ENTRY_IAT, ChunkId::Imports, Some(self.imports.iat()));
        directory(IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT, ChunkId::Delay, Some(self.delay.directory()));
        if dirs[IMAGE_DIRECTORY_ENTRY_RESOURCE].1 == 0
            && let Some(rsrc) = layout.sections.iter().find(|s| s.name == b".rsrc")
        {
            dirs[IMAGE_DIRECTORY_ENTRY_RESOURCE] =
                (rsrc.hdr.virtual_address.get(), rsrc.hdr.virtual_size.get());
        }

        // The x64 unwinder binary-searches the runtime function table.
        if layout.pdata.size != 0 {
            let loc = layout.pdata;
            let records = &mut image[loc.file_offset as usize..][..loc.size as usize];
            let (entries, tail) = records.as_chunks_mut::<12>();
            if !tail.is_empty() {
                fatal!("invalid .pdata size: {}", loc.size);
            }
            entries.par_sort_by_key(|entry| read_ul32(entry));
            dirs[IMAGE_DIRECTORY_ENTRY_EXCEPTION] = (loc.addr.rva, loc.size);
        }
        // The runtime provides the TLS directory and the load configuration
        // as ordinary data. Now that their relocations have been applied
        // we can inspect their contents and publish their addresses.
        if let Some(addr) = ctx.lookup_addr(b"_tls_used") {
            let tls = at_address(layout, image, addr, 40, "_tls_used");
            if layout.tls_alignment > 1 {
                let align = (layout.tls_alignment.trailing_zeros() + 1) << 20;
                let other = read_ul32(&tls[36..]) & !IMAGE_SCN_ALIGN_MASK;
                write_ul32(&mut tls[36..], other | align);
            }
            dirs[IMAGE_DIRECTORY_ENTRY_TLS] = (addr.rva, 40);
        }
        if let Some(addr) = ctx.lookup_addr(b"_load_config_used") {
            let data = at_address(layout, image, addr, 4, "_load_config_used");
            let len = read_ul32(data);
            if len as usize > data.len() {
                fatal!("invalid _load_config_used size: {len}");
            }
            GuardTables::check_load_config(ctx, &data[..len as usize]);
            dirs[IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG] = (addr.rva, len);
        }
        let entry = ctx.entry.map_or(0, |id| {
            ctx.symbol_addr(id)
                .unwrap_or_else(|| {
                    fatal!("undefined entry point: {}", display(ctx.symbols[id].name))
                })
                .rva
        });
        let headers = Headers {
            machine: E::MACHINE,
            image_base: ctx.image_base,
            entry,
            subsystem: ctx.args.subsystem.unwrap(),
            image_size: layout.image_size,
            headers_size: layout.headers_size,
            directories: dirs,
        };
        headers.write(&ctx.args, &layout.header_records(), image);
    }
}

fn at_address<'a>(
    layout: &Layout,
    buf: &'a mut [u8],
    addr: Address,
    min_size: usize,
    name: &str,
) -> &'a mut [u8] {
    if let Some(sec) = layout.sections.get(addr.section.wrapping_sub(1) as usize) {
        let hdr = sec.hdr;
        if let Some(size) = hdr.size.get().checked_sub(addr.offset)
            && size as usize >= min_size
        {
            let offset = hdr.data_offset.get() + addr.offset;
            return &mut buf[offset as usize..][..size as usize];
        }
    }
    fatal!("invalid location of {name}");
}

#[cold]
fn bad_relocation<E: Target>(ctx: &Context<E>, id: SectionId, rel: &Reloc, msg: &str) -> ! {
    let file = &ctx.files[id.file.index()];
    let sym = file.object().unwrap().symbols.get(rel.symbol.get() as usize).unwrap();
    let name = sym.name().unwrap_or(b"<unknown>");
    fatal!(
        "{}: ({}+{:#x}): {msg} against {} (type {:#x})",
        file.input,
        display(ctx.section(id).name),
        rel.offset.get(),
        display(name),
        rel.ty.get()
    );
}

pub(crate) fn relocate<E: Target>(ctx: &Context<E>, id: SectionId, buf: &mut [u8], debug: bool) {
    let sec = ctx.section(id);
    let rva = sec.addr.map_or(0, |a| a.rva);
    for rel in sec.relocs {
        let ty = rel.ty.get();
        if ty == 0 {
            continue;
        }
        let offset = rel.offset.get();
        let Some(dest) = buf.get_mut(offset as usize..) else {
            bad_relocation(ctx, id, rel, "relocation offset out of bounds");
        };
        let addr = match ctx.address(id.file, rel.symbol.get()) {
            Some(a) => a,
            // CodeView may refer to a discarded definition. Segment zero
            // marks a record that has no location in the linked image.
            None if debug => Address::default(),
            None => bad_relocation(ctx, id, rel, "relocation to a discarded section"),
        };
        E::relocate(dest, ty, addr, rva.wrapping_add(offset), ctx.image_base)
            .unwrap_or_else(|err| bad_relocation(ctx, id, rel, err));
    }
}

fn write_map<E: Target>(ctx: &Context<E>, layout: &Layout) -> std::io::Result<()> {
    let Some(path) = &ctx.args.map else { return Ok(()) };
    let mut out = BufWriter::new(std::fs::File::create(path)?);
    writeln!(
        out,
        " {}\n\n Preferred load address is {:016x}\n",
        ctx.args.output.display(),
        ctx.image_base
    )?;
    writeln!(out, " Start         Length     Name                   Class")?;
    for (i, sec) in layout.sections.iter().enumerate() {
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
        .iter()
        .filter_map(|(_, s)| {
            let addr = s.addr?;
            let def = s.owner?;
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
    let mut image = Image::new(ctx);
    image.assign_addresses(ctx);
    error::checkpoint();
    let mut file =
        OutputFile::open(&ctx.args.output, u64::from(image.layout.file_size), 0o777, false, true);
    let bytes = file.buf();
    image.write_sections(ctx, bytes);
    image.write_headers(ctx, bytes);
    error::checkpoint();
    let pdb = debug::prepare_pdb(ctx, &image.layout, bytes);
    if ctx.args.checksum {
        headers::write_checksum(bytes);
    }
    file.close();
    write_import_library(&ctx.args, &image.exports);
    if let Some(pdb) = pdb {
        let _t = ctx.timers.start("write_pdb");
        pdb.write();
    }
    write_map(ctx, &image.layout).unwrap_or_else(|e| fatal!("cannot write map file: {e}"));
}
