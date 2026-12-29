//! Control Flow Guard (CFG) checks indirect calls at run time. To build
//! its bitmap of valid call targets, the Windows loader reads a list of
//! function addresses from the image's load configuration. The CRT
//! supplies the load configuration as an ordinary COFF section, with
//! relocations against linker-defined symbols such as __guard_fids_table.
//!
//! The compiler gives us several kinds of targets, each in a section of
//! 32-bit COFF symbol indices. We turn each list into a sorted array of
//! distinct 32-bit RVAs.
//!
//! ```text
//!   .gfids$y     functions whose addresses are taken
//!   .giats$y     IAT slots used to take the address of an import
//!   .gljmp$y     places where longjmp can resume execution
//!   .gehcont$y   places where exception handling can resume execution
//!   .sxdata      safe exception handlers (i386 only, independent of CFG)
//! ```
//!
//! The size of these tables affects layout, which in turn determines
//! the RVAs. Collect symbolic targets after GC and ICF, reserve space
//! and align functions, then translate to RVAs once layout is fixed.

use mold_common::bytes::display;
use mold_common::endian::{read_ul32, read_ul64, write_ul32};
use mold_common::{fatal, warn};
use rayon::prelude::*;

use super::ChunkId;
use crate::arch::{Address, Target};
use crate::coff::IMAGE_SCN_MEM_EXECUTE;
use crate::context::Context;
use crate::input_files::FileId;
use crate::input_sections::SectionId;
use crate::symbol::{Origin, SymbolId};

// Bits of the compiler's @feat.00 symbol.
const FEAT_SAFE_SEH: u32 = 1;
const FEAT_GUARD_CF: u32 = 0x800;
const FEAT_GUARD_EHCONT: u32 = 0x4000;

// Bits of GuardFlags in IMAGE_LOAD_CONFIG_DIRECTORY.
const CF_INSTRUMENTED: u32 = 0x100;
const CF_FUNCTION_TABLE_PRESENT: u32 = 0x400;
const CF_LONGJUMP_TABLE_PRESENT: u32 = 0x1_0000;
const EH_CONTINUATION_TABLE_PRESENT: u32 = 0x40_0000;

const FIDS: usize = 0;
const IAT: usize = 1;
const LONGJMP: usize = 2;
const EHCONT: usize = 3;
const SAFE_SEH: usize = 4;

// Two distinct symbols can denote the same address, especially after
// ICF. Key ordinary symbols by the surviving section and byte offset.
// The linker creates the import code and data itself, so those entries
// have no input section to use as a key.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Entry {
    Section(SectionId, u32),
    Import(SymbolId), // Canonical symbol, resolved in global().
    DelayThunk(u32),
}

type Tables = [Vec<Entry>; 5];

#[derive(Default)]
pub struct GuardTables {
    entries: Tables,
    flags: u32,
    pub(super) no_seh: bool,
    size: u32,
    rvas: [Vec<u32>; 5],
}

impl GuardTables {
    pub fn collect<E: Target>(ctx: &Context<E>) -> Self {
        let safe_seh = ctx.syms.safe_seh.is_some() && should_emit_safe_seh(ctx);
        let mut flags = 0;
        if ctx.args.guard_cf {
            flags = CF_INSTRUMENTED | CF_FUNCTION_TABLE_PRESENT;
        } else {
            // Even without the linker flag, MSVC marks the image as
            // instrumented if any linked object was compiled with /guard:cf.
            if ctx.object_ids.iter().any(|id| ctx.files[id.index()].features & FEAT_GUARD_CF != 0) {
                flags = CF_INSTRUMENTED;
            }
            if !safe_seh {
                return Self { flags, ..Default::default() };
            }
        }
        if ctx.args.guard_longjmp {
            flags |= CF_LONGJUMP_TABLE_PRESENT;
        }
        if ctx.args.guard_ehcont {
            flags |= EH_CONTINUATION_TABLE_PRESENT;
        }

        // Keep appending to worker-local vectors while scanning files.
        // When reducing two vectors, append the smaller one to the larger.
        // We sort each table below, so the order of these merges is free.
        let mut entries = ctx
            .par_objects()
            .fold(Tables::default, |mut tables, (id, _)| {
                collect_file(ctx, id, &mut tables, safe_seh);
                tables
            })
            .reduce(Tables::default, |mut a, b| {
                for (dest, mut src) in a.iter_mut().zip(b) {
                    if dest.len() < src.len() {
                        std::mem::swap(dest, &mut src);
                    }
                    dest.extend(src);
                }
                a
            });

        if ctx.args.guard_cf {
            // The loader and other modules can call the entry point and exports.
            let exports = ctx.args.directives.exports.iter().filter_map(|e| e.symbol);
            for id in ctx.entry.into_iter().chain(exports) {
                if let Some(entry) = global(ctx, id, FIDS, true) {
                    entries[FIDS].push(entry);
                }
            }
        }

        entries.par_iter_mut().for_each(|v| {
            v.par_sort_unstable();
            v.dedup();
        });

        // Each address-taken delay import initially points to its own
        // resolver thunk. The IAT entries already contain symbol IDs.
        let [fids, iat, ..] = &mut entries;
        if !iat.is_empty() {
            for (id, offset) in ctx.delay_imports.loaders::<E>() {
                if iat.binary_search(&Entry::Import(id)).is_ok() {
                    fids.push(Entry::DelayThunk(offset));
                }
            }
        }
        // The CFG bitmap can distinguish a 16-byte aligned entry point
        // from an arbitrary address within the same 16-byte block. Align
        // code contributions now, before the layout pass packs them.
        entries[FIDS].par_iter().for_each(|&entry| {
            if let Entry::Section(id, _) = entry {
                ctx.section(id).update_alignment(16);
            }
        });

        let count = entries.iter().map(Vec::len).sum::<usize>();
        let size = u32::try_from(4 * count)
            .unwrap_or_else(|_| fatal!("Control Flow Guard tables exceed 4 GiB"));
        // When every object is SafeSEH-compatible but none registers
        // a handler, NO_SEH tells the loader to reject all handlers.
        let no_seh = safe_seh && entries[SAFE_SEH].is_empty();
        Self { entries, flags, no_seh, size, rvas: Default::default() }
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn finalize<E: Target>(ctx: &mut Context<E>) {
        let base = ctx.chunk_location(ChunkId::Guard).addr;
        let delay_text_rva = ctx.chunk_rva(ChunkId::DelayThunks);
        // Layout is final. Release each table of symbolic targets as
        // soon as it has been converted to RVAs.
        ctx.guard.rvas = std::mem::take(&mut ctx.guard.entries).map(|entries| {
            let mut rvas: Vec<_> = entries
                .into_par_iter()
                .filter_map(|entry| match entry {
                    Entry::Section(sec, offset) => sec.addr(&ctx.files).map(|a| a.plus(offset).rva),
                    Entry::Import(id) => ctx.symbols[id].addr.map(|a| a.rva),
                    Entry::DelayThunk(offset) => Some(delay_text_rva + offset),
                })
                .collect();

            // Aliases and zero-sized sections can still coincide at the
            // same RVA. Do not include duplicates in the count.
            rvas.par_sort_unstable();
            rvas.dedup();
            rvas
        });

        // The CRT refers to a nonempty table by VA. Assigning it a real
        // section here makes the relocation pass emit a base relocation
        // for that pointer. Counts, flags and null pointers are absolute.
        let mut offset = 0;
        let tables = ctx.syms.guard.into_iter().chain(ctx.syms.safe_seh);
        for ([table_id, count_id], rvas) in tables.zip(&ctx.guard.rvas) {
            let count = rvas.len() as u32;
            let table = if count == 0 { Address::absolute(0) } else { base.plus(offset) };
            ctx.symbols[table_id].addr = Some(table);
            ctx.symbols[count_id].addr = Some(Address::absolute(count));
            offset += 4 * count;
        }
        ctx.symbols[ctx.syms.guard_flags].addr = Some(Address::absolute(ctx.guard.flags));
    }

    pub fn write(&self, buf: &mut [u8]) {
        let mut buf = &mut buf[..self.size as usize];
        for rvas in &self.rvas {
            let (table, rest) = buf.split_at_mut(4 * rvas.len());
            for (out, &rva) in table.as_chunks_mut::<4>().0.iter_mut().zip(rvas) {
                write_ul32(out, rva);
            }
            buf = rest;
        }
        // Layout reserved an upper bound. A target can disappear if e.g.
        // the last reference to its import thunk was garbage-collected.
        buf.fill(0);
    }

    /// The CRT provides the load configuration, including the relocations
    /// against our symbols. Check the relocated fields read by the loader.
    pub fn check_load_config<E: Target>(ctx: &Context<E>, align: u32, off: u32, data: &[u8]) {
        if !ctx.args.guard_cf {
            return;
        }
        let word = E::WORD_SIZE as usize;
        if align < E::WORD_SIZE {
            warn!(
                "'_load_config_used' requires {word}-byte alignment (section alignment is {align})"
            );
        } else if !off.is_multiple_of(E::WORD_SIZE) {
            warn!("'_load_config_used' section offset {off:#x} is not aligned to {word} bytes");
        }

        // Offsets in IMAGE_LOAD_CONFIG_DIRECTORY32 and 64. Each table
        // address is followed by a pointer-sized count. GuardFlags is
        // always a DWORD, followed by 12 bytes of CodeIntegrity.
        let (fids, ehcont) = if E::IS_64 { (128, 264) } else { (80, 164) };
        let flags = fids + 2 * word;
        let iat = flags + 16;
        let longjmp = iat + 2 * word;
        let size = data.len();
        if size < flags + 4 {
            warn!("'_load_config_used' structure too small to include GuardFlags");
            return;
        }
        let check = |symbol: SymbolId, field: &str, actual: u64| {
            if let Some(addr) = ctx.symbol_addr(symbol)
                && actual != addr.va(ctx.image_base)
            {
                warn!("{field} not set correctly in '_load_config_used'");
            }
        };
        let read = |off: usize| {
            if E::IS_64 { read_ul64(&data[off..]) } else { u64::from(read_ul32(&data[off..])) }
        };
        let pair = |table: usize, offset: usize, field: &str| {
            if size < offset + 2 * word {
                warn!("'_load_config_used' structure too small to include {field}Count");
                return;
            }
            let [ptr, count] = ctx.syms.guard[table];
            check(ptr, &format!("{field}Table"), read(offset));
            check(count, &format!("{field}Count"), read(offset + word));
        };
        pair(FIDS, fids, "GuardCFFunction");
        check(ctx.syms.guard_flags, "GuardFlags", u64::from(read_ul32(&data[flags..])));
        if size >= longjmp {
            pair(IAT, iat, "GuardAddressTakenIatEntry");
        }
        if ctx.args.guard_longjmp {
            pair(LONGJMP, longjmp, "GuardLongJumpTarget");
        }
        if ctx.args.guard_ehcont {
            pair(EHCONT, ehcont, "GuardEHContinuation");
        }
    }
}

// By default emit a SafeSEH table only if every object contributing
// code was compiled with handler metadata. An explicit /safeseh makes
// an incompatible object a link error.
fn should_emit_safe_seh<E: Target>(ctx: &Context<E>) -> bool {
    if ctx.args.safe_seh == Some(false) {
        return false;
    }
    let incompatible = ctx.par_objects().find_first(|(_, file)| {
        file.features & FEAT_SAFE_SEH == 0
            && file.sections.iter().any(|s| {
                s.flags & IMAGE_SCN_MEM_EXECUTE != 0 && s.size != 0 && s.is_live_code_or_data()
            })
    });
    if let Some((_, file)) = incompatible {
        if ctx.args.safe_seh == Some(true) {
            fatal!("{} is not compatible with /safeseh", file.input);
        }
        return false;
    }
    true
}

fn collect_file<E: Target>(
    ctx: &Context<E>,
    file_id: FileId,
    entries: &mut Tables,
    safe_seh: bool,
) {
    let file = &ctx.files[file_id.index()];
    let guarded = ctx.args.guard_cf && file.features & FEAT_GUARD_CF != 0;
    let infer = ctx.args.guard_cf && !guarded;

    // An object compiled without CFG may contain thousands of relocations
    // against a handful of functions. Resolve each referenced symbol once
    // per file. The raw symbol indices are dense and local to this file,
    // so one byte per symbol suffices and no synchronization is needed.
    let mut seen = if infer { vec![false; file.symbols.len()] } else { vec![] };
    for sec in &file.sections {
        // Without compiler metadata, conservatively assume that any
        // relocation to a function takes its address. On x64 even REL32
        // can be used for this purpose, e.g. by a RIP-relative LEA.
        if infer && sec.is_live_code_or_data() {
            for r in sec.relocs(file) {
                let raw = r.symbol.get();
                if r.ty.get() == 0 || seen[raw as usize] {
                    continue;
                }
                seen[raw as usize] = true;
                if let Some(entry) = target(ctx, file_id, raw, FIDS, true) {
                    entries[FIDS].push(entry);
                }
            }
            continue;
        }
        let table = match sec.name {
            b".sxdata" if safe_seh => SAFE_SEH,
            b".gfids$y" if guarded => FIDS,
            b".giats$y" if guarded => IAT,
            b".gljmp$y" if guarded && ctx.args.guard_longjmp => LONGJMP,
            b".gehcont$y" if ctx.args.guard_ehcont && file.features & FEAT_GUARD_EHCONT != 0 => {
                EHCONT
            }
            _ => continue,
        };
        // An associative .gfids$y section can belong to a vtable. When
        // GC drops the vtable, its entries cease to take the addresses
        // of the virtual methods, even if those methods are still live.
        if !sec.is_live() {
            continue;
        }
        let (indices, trailing) = sec.data(file).as_chunks::<4>();
        if !trailing.is_empty() {
            warn!("{}: ignoring malformed {} section", file.input, display(sec.name));
            continue;
        }
        for bytes in indices {
            let raw = read_ul32(bytes);
            if file.symbols.get(raw as usize).is_none_or(|&id| id == SymbolId::AUX) {
                warn!("{}: invalid symbol index {raw} in {}", file.input, display(sec.name));
                continue;
            }
            if let Some(entry) = target(ctx, file_id, raw, table, false) {
                entries[table].push(entry);
            }
        }
    }
}

// An explicit guard record can name a label with no function type.
// Even the input section need not be executable, as /merge or /section
// can change its permissions. Only use these hints to infer targets from
// ordinary relocations, the entry point and exports.
fn target<E: Target>(
    ctx: &Context<E>,
    file: FileId,
    raw: u32,
    table: usize,
    infer: bool,
) -> Option<Entry> {
    let obj = &ctx.files[file.index()];
    let id = obj.symbols[raw as usize];
    if id.is_global() {
        return global(ctx, id, table, infer);
    }
    let Origin::Section(sec, off) = obj.local_origin(file, raw) else { return None };
    if infer && !is_function(ctx, file, raw) {
        return None;
    }
    section(ctx, sec, off, infer)
}

fn global<E: Target>(ctx: &Context<E>, id: SymbolId, table: usize, infer: bool) -> Option<Entry> {
    let id = ctx.canonical(id);
    let sym = &ctx.symbols[id];
    match sym.origin {
        Origin::Section(sec, off) => {
            if infer {
                // A reference in this file may have no type. Inspect the
                // prevailing definition in the file that supplied it.
                let def = sym.owner()?;
                let raw = ctx.files[def.file.index()].globals[def.index as usize].raw;
                if !is_function(ctx, def.file, raw) {
                    return None;
                }
            }
            section(ctx, sec, off, infer)
        }
        Origin::Import(_, true) if table == FIDS => Some(Entry::Import(id)),
        Origin::Import(_, false) | Origin::LocalImport(_) if table == IAT => {
            Some(Entry::Import(id))
        }
        _ => None,
    }
}

fn is_function<E: Target>(ctx: &Context<E>, file: FileId, raw: u32) -> bool {
    // Bits 4 and 5 of Type encode the first COFF derived type.
    // IMAGE_SYM_DTYPE_FUNCTION has value 2.
    ctx.files[file.index()]
        .object()
        .and_then(|obj| obj.symbols.get(raw as usize))
        .is_some_and(|sym| sym.ty() & 0x30 == 0x20)
}

fn section<E: Target>(ctx: &Context<E>, id: SectionId, off: u32, infer: bool) -> Option<Entry> {
    let id = ctx.section(id).replacement().unwrap_or(id);
    let sec = ctx.section(id);
    if !sec.is_live_code_or_data() || (infer && sec.flags & IMAGE_SCN_MEM_EXECUTE == 0) {
        return None;
    }
    Some(Entry::Section(id, off))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;
    use crate::chunks::delay_imports::DelayImports;
    use crate::cmdline::Args;
    use crate::coff::*;
    use crate::input_files::{FileKind, Input};
    use mold_common::mem::leak_bytes;

    const TEXT: Address = Address { section: 1, rva: 0x1000, offset: 0 };
    const RDATA: Address = Address { section: 2, rva: 0x2000, offset: 0 };

    fn fixture() -> Context<X86_64> {
        fixture_with_relocs(&[])
    }

    fn fixture_with_relocs(relocs: &[Reloc]) -> Context<X86_64> {
        // Three code sections, one of which was garbage-collected, with
        // functions, local continuation labels and an imported function.
        let sections: &[(&[u8], &[u8])] = &[
            (b".text", &[0x90; 8]),
            (b".text", &[0xc3]),
            (b".text", &[0xc3]),
            (b".gfids$y", &[1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0]),
            (b".giats$y", &[5, 0, 0, 0]),
            (b".gljmp$y", &[2, 0, 0, 0]),
            (b"/4", &[3, 0, 0, 0]), // .gehcont$y
        ];
        let mut data = vec![0; 20 + 40 * sections.len()];
        for (i, &(name, bytes)) in sections.iter().enumerate() {
            let mut hdr = SectionHeader::default();
            hdr.name[..name.len()].copy_from_slice(name);
            if name == b".text" {
                hdr.characteristics.set(IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_ALIGN_1BYTES);
            }
            hdr.data_offset.set(data.len() as u32);
            hdr.size.set(bytes.len() as u32);
            data.extend_from_slice(bytes);
            if i == 0 {
                hdr.reloc_offset.set(data.len() as u32);
                hdr.num_relocs.set(relocs.len() as u16);
                for rel in relocs {
                    data.extend_from_slice(rel.as_bytes());
                }
            }
            hdr.write(&mut data[20 + 40 * i..]);
        }
        FileHeader {
            machine: U16::new(X86_64::MACHINE),
            num_sections: U16::new(sections.len() as u16),
            symbol_offset: U32::new(data.len() as u32),
            num_symbols: U32::new(7),
            ..Default::default()
        }
        .write(&mut data);
        for (i, (section, value)) in
            [(1, 0), (2, 0), (1, 4), (1, 5), (3, 0), (0, 0), (0xffff, 0x4800)]
                .into_iter()
                .enumerate()
        {
            let mut sym = Symbol16 {
                section_number: U16::new(section),
                value: U32::new(value),
                storage_class: IMAGE_SYM_CLASS_STATIC,
                ..Default::default()
            };
            match i {
                0 | 1 => sym.ty.set(0x20),
                5 => {
                    sym.name = *b"__imp_f\0";
                    sym.storage_class = IMAGE_SYM_CLASS_EXTERNAL;
                }
                6 => sym.name = *b"@feat.00",
                _ => (),
            }
            data.extend_from_slice(sym.as_bytes());
        }
        data.extend_from_slice(b"\x0f\0\0\0.gehcont$y\0");

        let mut ctx = Context::new(Args {
            guard_cf: true,
            guard_longjmp: true,
            guard_ehcont: true,
            delay_loads: vec!["LIB.dll".into()],
            ..Default::default()
        });
        let input = Input { name: b"g.obj", archive: None, data: leak_bytes(data) };
        crate::reader::parse_inputs::<X86_64>(&mut ctx, rayon::iter::once((input, false)));
        ctx.object_ids.push(FileId(0));
        let header = ImportHeader {
            sig2: U16::new(0xffff),
            machine: U16::new(X86_64::MACHINE),
            size: U32::new(10),
            type_info: U16::new(IMPORT_NAME << 2),
            ..Default::default()
        };
        let input = Input {
            name: b"f.obj",
            archive: None,
            data: leak_bytes([header.as_bytes(), b"f\0lib.dll\0"].concat()),
        };
        crate::reader::parse_inputs::<X86_64>(&mut ctx, rayon::iter::once((input, false)));
        ctx.other_ids.push(FileId(1));
        let id = ctx.symbols.lookup(b"__imp_f").unwrap();
        ctx.symbols[id].origin = Origin::Import(FileId(1), false);
        ctx.symbols[id].addr = Some(RDATA.plus(128));
        let id = ctx.symbols.intern(b"_load_config_used");
        ctx.symbols[id].addr = Some(RDATA.plus(256));
        let file = &mut ctx.files[0];
        file.parse_sections().unwrap();
        for (i, sec) in file.sections.iter_mut().enumerate() {
            *sec.live.get_mut() = i != 2;
        }
        file.sections[0].set_addr(TEXT.plus(32));
        file.sections[1].set_addr(TEXT);
        ctx.chunk_location_mut(ChunkId::Guard).addr = RDATA;
        ctx.chunk_location_mut(ChunkId::DelayThunks).addr = TEXT.plus(16);
        ctx
    }

    #[test]
    fn guard_tables() {
        let mut ctx = fixture();
        let FileKind::Import(imp) = ctx.files[1].kind else { unreachable!() };
        let f = crate::chunks::imports::Import::test(&mut ctx.symbols, imp, false);
        ctx.delay_imports = DelayImports::new::<X86_64>(&[f], false);
        ctx.guard = GuardTables::collect(&ctx);
        assert_eq!(ctx.files[0].sections[1].alignment(), 16);
        assert_eq!(ctx.guard.size(), 24);
        GuardTables::finalize(&mut ctx);
        let mut bytes = [0; 24];
        ctx.guard.write(&mut bytes);
        // Two live functions and a delay resolver, an IAT slot, a longjmp
        // destination and an exception handler continuation.
        let values = bytes.as_chunks::<4>().0.iter().map(|a| read_ul32(a)).collect::<Vec<_>>();
        assert_eq!(values, [0x1000, 0x1010, 0x1020, 0x2080, 0x1024, 0x1025]);
        assert_eq!(ctx.lookup_addr(b"__guard_fids_table"), Some(RDATA));
        assert_eq!(ctx.lookup_addr(b"__guard_fids_count"), Some(Address::absolute(3)));
        assert_eq!(ctx.lookup_addr(b"__guard_iat_table"), Some(RDATA.plus(12)));
        assert_eq!(ctx.lookup_addr(b"__guard_eh_cont_table"), Some(RDATA.plus(20)));
        assert_eq!(ctx.lookup_addr(b"__guard_flags"), Some(Address::absolute(0x410500)));
    }

    #[test]
    fn direct_delay_call() {
        // Only a direct call to f survived GC. The .giats$y record is
        // still live, so CFG needs both the IAT slot and its resolver.
        let mut ctx = fixture();
        ctx.args.gc = true;
        let iat = ctx.symbols.lookup(b"__imp_f").unwrap();
        ctx.symbols[iat].addr = None;
        let f = ctx.symbols.lookup(b"f").unwrap();
        ctx.symbols[f].origin = Origin::Import(FileId(1), true);
        *ctx.symbols[f].referenced.get_mut() = true;
        (ctx.imports, ctx.delay_imports) = crate::chunks::imports::Imports::collect(&ctx);
        ctx.guard = GuardTables::collect(&ctx);
        ctx.delay_imports.assign_data::<X86_64>(&mut ctx.symbols, RDATA);
        ctx.delay_imports.assign_thunks::<X86_64>(&mut ctx.symbols, TEXT.plus(16));
        ctx.chunk_location_mut(ChunkId::Guard).addr = RDATA.plus(128);
        GuardTables::finalize(&mut ctx);
        assert_eq!(ctx.guard.rvas[IAT], [RDATA.rva]);
        assert_eq!(ctx.guard.rvas[FIDS], [0x1000, 0x1010, 0x1020]);
        assert!(ctx.symbols[f].addr.is_some());
    }

    #[test]
    fn exported_alias() {
        let mut ctx = fixture();
        ctx.args.delay_loads.clear();
        let thunk = ctx.symbols.lookup(b"f").unwrap();
        ctx.symbols[thunk].origin = Origin::Import(FileId(1), true);
        ctx.symbols[thunk].addr = Some(TEXT.plus(16));
        let alias = ctx.symbols.intern(b"alias");
        ctx.symbols[alias].origin = Origin::Alias(thunk);

        // Two names for the same exported import thunk add one call target.
        for id in [alias, thunk] {
            ctx.args
                .directives
                .exports
                .push(crate::cmdline::Export { symbol: Some(id), ..Default::default() });
        }
        ctx.guard = GuardTables::collect(&ctx);
        assert_eq!(ctx.guard.size(), 24);
        GuardTables::finalize(&mut ctx);
        assert_eq!(ctx.guard.rvas[FIDS], [0x1000, 0x1010, 0x1020]);
    }

    #[test]
    fn explicit_guard_target() {
        // /section can grant execute permission after table collection.
        let mut ctx = fixture();
        ctx.files[0].sections[0].flags &= !IMAGE_SCN_MEM_EXECUTE;
        assert!(target(&ctx, FileId(0), 0, FIDS, true).is_none());
        assert!(target(&ctx, FileId(0), 0, FIDS, false).is_some());
    }

    #[test]
    fn discarded_metadata() {
        let mut ctx = fixture();
        *ctx.files[0].sections[3].live.get_mut() = false;
        ctx.args.guard_ehcont = false;
        ctx.args.guard_longjmp = false;
        ctx.args.delay_loads.clear();
        ctx.guard = GuardTables::collect(&ctx);
        assert_eq!(ctx.guard.size(), 4);
        GuardTables::finalize(&mut ctx);
        assert_eq!(ctx.lookup_addr(b"__guard_fids_count"), Some(Address::absolute(0)));
        assert_eq!(ctx.lookup_addr(b"__guard_iat_table"), Some(RDATA));
        assert_eq!(ctx.lookup_addr(b"__guard_flags"), Some(Address::absolute(0x500)));
    }

    #[test]
    fn instrumented_input() {
        let mut ctx = fixture();
        ctx.args.guard_cf = false;
        ctx.guard = GuardTables::collect(&ctx);
        assert_eq!(ctx.guard.size(), 0);
        GuardTables::finalize(&mut ctx);
        assert_eq!(ctx.lookup_addr(b"__guard_flags"), Some(Address::absolute(0x100)));
        assert_eq!(ctx.lookup_addr(b"__guard_fids_table"), Some(Address::absolute(0)));
    }

    #[test]
    fn uninstrumented_input() {
        let reloc = |i| Reloc {
            ty: U16::new(IMAGE_REL_AMD64_REL32),
            symbol: U32::new(i),
            ..Default::default()
        };
        let mut ctx =
            fixture_with_relocs(&[reloc(0), reloc(0), reloc(1), reloc(3), reloc(4), reloc(5)]);
        let file = &mut ctx.files[0];
        file.features = 0;
        file.sections[1].set_replacement(SectionId::new(FileId(0), 0));
        ctx.guard = GuardTables::collect(&ctx);
        // Only live function symbols. The second function folded into the first.
        assert_eq!(ctx.guard.size(), 4);
        GuardTables::finalize(&mut ctx);
        let mut bytes = [0; 4];
        ctx.guard.write(&mut bytes);
        assert_eq!(read_ul32(&bytes), 0x1020);
        assert_eq!(ctx.lookup_addr(b"__guard_iat_table"), Some(Address::absolute(0)));
    }
}
