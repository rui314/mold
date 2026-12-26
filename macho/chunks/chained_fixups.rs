//! This file creates the chained fixups, the newer of the two forms in
//! which a Mach-O image tells dyld, the dynamic loader, how to fix up its
//! pointers as it is loaded. The macOS linker uses them by default for
//! recent deployment targets, such as macOS 12 and later; the older form is
//! LC_DYLD_INFO's opcode streams (see rebase_info.rs and bind_info.rs).
//!
//! As on ELF, a pointer needs a fixup in two cases. It may hold an address
//! in the image itself, which must be adjusted by however far the image
//! lands from the address it was linked at (a "rebase", which is what
//! `R_*_RELATIVE` does on ELF), or it may hold the address of a symbol in
//! another image (a "bind", which is what a dynamic relocation naming a
//! symbol does). ELF lists such places in relocation sections. With chained
//! fixups, the pointer slots themselves carry the information: instead of
//! its value, each slot holds a 64-bit word that encodes either the rebase
//! target or an index into a table of imported symbols (with a small
//! addend), plus the distance to the next slot that needs a fixup in the
//! same page. The slots of a page thus form a linked list, a "chain", which
//! dyld walks to write the real values.
//!
//! What remains for __LINKEDIT is the LC_DYLD_CHAINED_FIXUPS payload: a
//! header, the offset of the first fixup in each page of each segment, the
//! import table and the imported symbols' names. This file builds the
//! payload and writes the chains into the output's data. An image with
//! chained fixups binds every symbol at load time; there is no lazy binding
//! (see stub_helper.rs).

use mold_common::bytes::display;
use mold_common::endian::{read_ul64, write_ul64};
use mold_common::{error, fatal, warn};
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::{ChunkHeader, OutputSegment, output_section, rebase_info};
use crate::cmdline::Treatment;
use crate::context::Context;
use crate::input_files::{FileId, data_blob_fields};
use crate::macho::*;
use crate::symbol::{NONE, Symbol, SymbolId};

#[derive(Debug)]
pub struct ChainedFixupsSection {
    pub hdr: ChunkHeader,
    /// The encoded payload, built during layout.
    pub contents: Vec<u8>,
    /// Every dynamic fixup, sorted by address.
    pub fixups: Vec<Fixup>,
    /// The import table: (symbol, table addend), in the order the binds
    /// first name them; and each entry's index.
    pub imports: Vec<(SymbolId, u64)>,
    pub ordinals: ImportOrdinals,
    /// Set when an x86-64 image laid out for chained fixups gets classic
    /// dyld info instead, for an unaligned pointer.
    pub disabled: bool,
}

/// Each import's index in the table, by (symbol, table addend).
pub type ImportOrdinals = std::collections::HashMap<(SymbolId, u64), usize>;

impl ChainedFixupsSection {
    pub fn new() -> Self {
        Self {
            hdr: ChunkHeader::linkedit(),
            contents: Vec::new(),
            fixups: Vec::new(),
            imports: Vec::new(),
            ordinals: std::collections::HashMap::new(),
            disabled: false,
        }
    }
}

impl Default for ChainedFixupsSection {
    fn default() -> Self {
        Self::new()
    }
}

/// What build_chained_fixups makes, for the caller to store on the
/// context: the encoded payload, the fixups, the import table and each
/// import's index.
pub type ChainedFixups = (Vec<u8>, Vec<Fixup>, Vec<(SymbolId, u64)>, ImportOrdinals);

/// One pointer in a chain. Keep the signing information here, not on
/// every input relocation. This is 24 bytes on all targets.
#[derive(Clone, Copy, Debug)]
pub struct Fixup {
    addr: u64,
    sym: SymbolId, // NONE for a rebase
    addend: u64,
    // Upper 32 bits of an authenticated pointer in the object: the
    // auth bit, key, address diversity and discriminator. The same
    // bits go into the chain, for both a bind and a rebase.
    auth: u32,
}

impl Fixup {
    fn rebase(addr: u64) -> Self {
        Self { addr, sym: NONE, addend: 0, auth: 0 }
    }

    fn bind(addr: u64, sym: SymbolId, addend: u64) -> Self {
        Self { addr, sym, addend, auth: 0 }
    }

    // Binds with an inline addend share the symbol's addend-0 entry.
    // arm64e has a signed 19-bit field instead of an unsigned byte,
    // but on authenticated pointers the signing data takes its place.
    fn table_addend<E: Target>(&self) -> u64 {
        let inline = if E::ARM64E {
            self.auth == 0 && (-(1 << 18)..(1 << 18)).contains(&(self.addend as i64))
        } else {
            self.addend <= 255
        };
        if inline { 0 } else { self.addend }
    }
}

/// The import table: an entry per distinct (symbol, table addend), in
/// the order the binds first name them.
fn import_table<E: Target>(fixups: &[Fixup]) -> (Vec<(SymbolId, u64)>, ImportOrdinals) {
    let mut imports = Vec::new();
    let mut ordinals = ImportOrdinals::new();
    for fixup in fixups {
        if fixup.sym == NONE {
            continue;
        }
        let key = (fixup.sym, fixup.table_addend::<E>());
        ordinals.entry(key).or_insert_with(|| {
            imports.push(key);
            imports.len() - 1
        });
    }
    (imports, ordinals)
}

/// From macOS 12 and iOS 15 on, rebase targets are image offsets
/// rather than VM addresses. An authenticated rebase always holds an
/// offset. ld-prime uses the original arm64e format if asked for
/// -no_fixup_chains even on a newer OS.
pub(crate) fn pointer_format<E: Target>(ctx: &Context<E>) -> u16 {
    let modern = ctx.args.targets(&crate::cmdline::VERSION_2021_FALL);
    if E::ARM64E {
        if ctx.args.without_dyld() {
            DYLD_CHAINED_PTR_ARM64E_KERNEL
        } else if modern && !ctx.args.no_fixup_chains {
            DYLD_CHAINED_PTR_ARM64E_USERLAND24
        } else {
            DYLD_CHAINED_PTR_ARM64E
        }
    } else if ctx.args.static_link || modern {
        DYLD_CHAINED_PTR_64_OFFSET
    } else {
        DYLD_CHAINED_PTR_64
    }
}

fn pad(buf: &mut Vec<u8>, align: usize) {
    buf.resize(buf.len().next_multiple_of(align), 0);
}

/// Builds the LC_DYLD_CHAINED_FIXUPS payload. Instead of opcode
/// streams, chained fixups store, per page of each segment, the offset
/// of the first fixup; each 64-bit fixup word in the data itself then
/// encodes its target (a rebase value or an import ordinal) plus the
/// distance to the next fixup in the page, forming a chain dyld walks.
/// The payload is a header, the starts of the chains, the import table
/// and the imports' names. Returns None if the image must have classic
/// dyld info instead (see check_pointer_alignment).
pub fn build_chained_fixups<E: Target>(ctx: &Context<E>) -> Option<ChainedFixups> {
    // An image with nothing to fix up still gets the payload (a
    // header and a starts table with no pages), as ld64 writes it:
    // dyld reads the format from the load command, and its absence
    // would mean classic dyld info.
    let (fixups, unaligned) = collect_fixups(ctx);
    if !check_pointer_alignment(ctx, &fixups, unaligned, true) {
        return None;
    }
    let (imports, ordinals) = import_table::<E>(&fixups);
    let ordinal_bits = match pointer_format(ctx) {
        DYLD_CHAINED_PTR_ARM64E | DYLD_CHAINED_PTR_ARM64E_KERNEL => 16,
        _ => 24,
    };
    if imports.len() > 1 << ordinal_bits {
        fatal!("too many imports for chained fixups ({} entries)", imports.len());
    }
    let format = import_format(&imports);

    let mut buf = Vec::new();
    // dyld_chained_fixups_header; the offsets are backpatched.
    push32(&mut buf, 0); // fixups_version
    push32(&mut buf, 0); // starts_offset
    push32(&mut buf, 0); // imports_offset
    push32(&mut buf, 0); // symbols_offset
    push32(&mut buf, imports.len() as u32);
    push32(&mut buf, format);
    push32(&mut buf, 0); // symbols_format: uncompressed
    pad(&mut buf, 8);

    let starts_offset = buf.len();
    buf[4..8].copy_from_slice(&(starts_offset as u32).to_le_bytes());
    write_starts_in_image(ctx, &mut buf, &fixups);

    // The import table, aligned only as its entries need: 4 bytes, or 8
    // for 64-bit addends.
    pad(&mut buf, if format == DYLD_CHAINED_IMPORT_ADDEND64 { 8 } else { 4 });
    let imports_offset = buf.len();
    buf[8..12].copy_from_slice(&(imports_offset as u32).to_le_bytes());
    write_imports(ctx, &mut buf, &imports, format);

    // The imports' names, after a leading NUL.
    let symbols_offset = buf.len();
    buf[12..16].copy_from_slice(&(symbols_offset as u32).to_le_bytes());
    buf.push(0);
    for &(sym, _) in &imports {
        buf.extend_from_slice(ctx.symbols[sym].name());
        buf.push(0);
    }
    pad(&mut buf, 8);

    Some((buf, fixups, imports, ordinals))
}

/// The import table's format: the narrowest whose entries hold every
/// import's table addend.
fn import_format(imports: &[(SymbolId, u64)]) -> u32 {
    let max_addend = imports.iter().map(|&(_, a)| a).max().unwrap_or(0);
    if max_addend == 0 {
        DYLD_CHAINED_IMPORT
    } else if imports.iter().all(|&(_, a)| i32::try_from(a as i64).is_ok()) {
        DYLD_CHAINED_IMPORT_ADDEND
    } else {
        DYLD_CHAINED_IMPORT_ADDEND64
    }
}

/// Appends dyld_chained_starts_in_image: an entry per segment command,
/// the offset of the segment's starts table, which follow, each
/// 8-aligned, with the offset of each page's first fixup.
fn write_starts_in_image<E: Target>(ctx: &Context<E>, buf: &mut Vec<u8>, fixups: &[Fixup]) {
    let starts_offset = buf.len();
    // One per segment command: a -preload image's __LINKEDIT has none.
    let seg_count = ctx.segments.len() - usize::from(ctx.args.preload);
    push32(buf, seg_count as u32);
    let seg_info_table = buf.len();
    for _ in 0..seg_count {
        push32(buf, 0);
    }

    // A segment's offset counts from the image's own address, which
    // -image_base may move.
    let image_base = ctx.mach_header.hdr.addr;
    for (seg_idx, seg) in ctx.segments.iter().enumerate() {
        let fx = segment_fixups(fixups, seg);
        if fx.is_empty() {
            continue;
        }

        pad(buf, 8);
        let off = buf.len() - starts_offset;
        let ent = seg_info_table + seg_idx * 4;
        buf[ent..ent + 4].copy_from_slice(&(off as u32).to_le_bytes());

        // dyld reads chains only in 4 KiB or 16 KiB pages, which an
        // arm64 image's -segalign sets.
        let page_size = chain_page_size(ctx);
        if !matches!(page_size, 0x1000 | 0x4000) {
            error!("chained fixups need a -segalign of 0x1000 or 0x4000, not {page_size:#x}");
            break;
        }
        let npages =
            ((fx.last().unwrap().addr + 1 - seg.cmd.vmaddr.get()).div_ceil(page_size)) as usize;
        // The record is 22 bytes of fields plus one u16 per page; its
        // size counts just those, without padding.
        push32(buf, 22 + npages as u32 * 2);
        push16(buf, page_size as u16);
        push16(buf, pointer_format(ctx));
        // A layout in error may put a segment below the image base; the
        // table is never written then.
        push64(buf, seg.cmd.vmaddr.get().wrapping_sub(image_base));
        push32(buf, 0); // max_valid_pointer
        push16(buf, npages as u16);
        let mut j = 0;
        for i in 0..npages {
            let page_addr = seg.cmd.vmaddr.get() + i as u64 * page_size;
            while j < fx.len() && fx[j].addr < page_addr {
                j += 1;
            }
            if j < fx.len() && fx[j].addr < page_addr + page_size {
                push16(buf, (fx[j].addr - page_addr) as u16);
            } else {
                push16(buf, DYLD_CHAINED_PTR_START_NONE);
            }
        }
    }
}

/// Appends the import table's entries in `format`. Each import names a
/// string of its own, repeated for a symbol imported with several
/// addends.
fn write_imports<E: Target>(
    ctx: &Context<E>,
    buf: &mut Vec<u8>,
    imports: &[(SymbolId, u64)],
    format: u32,
) {
    // The names follow a leading NUL.
    let mut name_off: u32 = 1;
    for &(sym, addend) in imports {
        let weak = ctx.symbols[sym].is_weak_ref() as u32;
        match format {
            DYLD_CHAINED_IMPORT => {
                let ordinal = import_ordinal(ctx, sym, 8) as u32;
                push32(buf, ordinal | (weak << 8) | (name_off << 9));
            }
            DYLD_CHAINED_IMPORT_ADDEND => {
                let ordinal = import_ordinal(ctx, sym, 8) as u32;
                push32(buf, ordinal | (weak << 8) | (name_off << 9));
                push32(buf, addend as u32);
            }
            _ => {
                let ordinal = import_ordinal(ctx, sym, 16);
                push64(buf, ordinal | ((weak as u64) << 16) | ((name_off as u64) << 32));
                push64(buf, addend);
            }
        }
        name_off += ctx.symbols[sym].name().len() as u32 + 1;
    }
}

/// The library ordinal an import's entry holds, in its `bits`. An
/// import names its dylib; one of this image's own weak definitions is
/// bound by weak lookup (ordinal -3), which makes dyld search every
/// loaded image for the coalesced winner, a class bound to the image
/// itself names it (0), and an interposable export is a flat lookup (-2)
/// under -flat_namespace and the image itself (0) otherwise.
fn import_ordinal<E: Target>(ctx: &Context<E>, sym: SymbolId, bits: u32) -> u64 {
    let special = |ordinal: i32| (ordinal as i64 as u64) & ((1u64 << bits) - 1);
    let sym = &ctx.symbols[sym];
    match sym.file() {
        Some(FileId::Dylib(_)) if !sym.binds_weak_lookup(ctx) => {
            chained_import_ordinal(ctx, sym, bits)
        }
        _ if sym.binds_to_self(ctx) => BIND_SPECIAL_DYLIB_SELF as u64,
        _ if sym.is_interposable_export(ctx) && !sym.binds_weak_lookup(ctx) => {
            special(sym.export_bind_ordinal(ctx))
        }
        _ if sym.is_dtrace_pointer_target() => special(BIND_SPECIAL_DYLIB_FLAT_LOOKUP),
        _ => special(BIND_SPECIAL_DYLIB_WEAK_LOOKUP),
    }
}

/// The library ordinal as the chained-fixups import formats encode
/// it in a `bits`-wide field: dylib ordinals as they are, the
/// special ones as negative values in the field's two's complement,
/// and, unlike the bind opcodes, the main executable as -1 (0 is
/// the image itself there).
fn chained_import_ordinal<E: Target>(ctx: &Context<E>, sym: &Symbol, bits: u32) -> u64 {
    let ordinal = match sym.bind_ordinal(ctx) {
        BIND_SPECIAL_DYLIB_MAIN_EXECUTABLE => -1i64,
        n => n as i64,
    };
    (ordinal as u64) & ((1u64 << bits) - 1)
}

/// The pages the fixup chains of a segment are cut into, from its start:
/// a chain stays in one page, which dyld takes to be 4 KiB or 16 KiB
/// long. An arm64 image's are its segment alignment (no other is
/// accepted with fixups). Kernel collections and x86-64 images always
/// have 4 KiB pages.
fn chain_page_size<E: Target>(ctx: &Context<E>) -> u64 {
    if E::CPUTYPE == CPU_TYPE_X86_64 || ctx.args.is_kernel_or_kext() {
        0x1000
    } else {
        ctx.args.segment_align
    }
}

/// A __chain_starts chain has 4-byte strides, with an 11-bit next
/// field on arm64e and a 12-bit one otherwise.
fn max_chain_stride<E: Target>() -> u64 {
    if E::ARM64E { 0x7ff * 4 } else { 0xfff * 4 }
}

/// The chains of an image whose starts __TEXT,__chain_starts lists
/// (-fixup_chains_section): each segment's fixups chain on from the
/// first, a chain ending where the next fixup is out of its stride's
/// reach - none is cut at a page, as dyld would need. Returns each
/// chain's start, an offset from the image's address.
pub fn section_chain_starts<E: Target>(ctx: &Context<E>) -> Vec<u32> {
    let (fixups, _) = collect_fixups(ctx);
    let base = ctx.mach_header.hdr.addr;
    let mut starts = Vec::new();
    for seg in &ctx.segments {
        let fx = segment_fixups(&fixups, seg);
        for (i, f) in fx.iter().enumerate() {
            if i == 0 || f.addr - fx[i - 1].addr > max_chain_stride::<E>() {
                starts.push(f.addr.wrapping_sub(base) as u32);
            }
        }
    }
    starts
}

/// Encode the pointers in this chunk. The last one can link to a
/// pointer in another chunk, so look ahead in the segment's sorted
/// fixups. Only the next address is needed, never the other chunk's bytes.
pub fn write_fixup_chains<E: Target>(
    ctx: &Context<E>,
    seg: &OutputSegment,
    hdr: &ChunkHeader,
    buf: &mut [u8],
) -> Result<(), String> {
    let fx = segment_fixups(&ctx.chained_fixups.fixups, seg);
    let start = fx.partition_point(|f| f.addr < hdr.addr);
    let end = hdr.addr + hdr.size;
    let page_shift = chain_page_size(ctx).trailing_zeros();
    let format = pointer_format(ctx);
    let stride = match format {
        DYLD_CHAINED_PTR_ARM64E | DYLD_CHAINED_PTR_ARM64E_USERLAND24 => 8,
        _ => 4,
    };
    let max_next = if E::ARM64E { 0x7ff } else { 0xfff };
    let page = |addr: u64| (addr - seg.cmd.vmaddr.get()) >> page_shift;
    for i in start..fx.len() {
        let f = &fx[i];
        let addr = f.addr;
        if addr >= end {
            break;
        }
        if !addr.is_multiple_of(stride) {
            return Err(format!("unaligned fixup at {addr:#x}"));
        }
        let next = match fx.get(i + 1) {
            None => 0,
            Some(g) if ctx.args.fixup_chains_section => {
                let delta = g.addr - addr;
                if delta > max_chain_stride::<E>() { 0 } else { delta / stride }
            }
            Some(g) if page(g.addr) == page(addr) => (g.addr - addr) / stride,
            _ => 0,
        };
        if next > max_next {
            return Err(format!(
                "distance between fixups ({}) is not encodable in chain at {addr:#x}",
                next * stride
            ));
        }

        let off = (addr - hdr.addr) as usize;
        let payload = if f.sym != NONE {
            bind_word(ctx, f)
        } else {
            let val = read_ul64(&buf[off..]);
            let Some(word) = rebase_word(ctx, f, val, format) else {
                return Err(format!(
                    "rebase target unencodable at {addr:#x} in {},{} (value {val:#x}); re-link with -no_fixup_chains",
                    display(hdr.segname),
                    display(hdr.sectname)
                ));
            };
            word
        };
        write_ul64(&mut buf[off..], payload | (next << 51));
    }
    Ok(())
}

/// A bind encodes an import ordinal plus whatever addend is not
/// already in the import table.
fn bind_word<E: Target>(ctx: &Context<E>, f: &Fixup) -> u64 {
    let table = f.table_addend::<E>();
    let ordinal = ctx.chained_fixups.ordinals[&(f.sym, table)] as u64;
    let inline = f.addend.wrapping_sub(table);
    if E::ARM64E {
        ordinal | (1 << 62) | ((u64::from(f.auth) | (inline & 0x7ffff)) << 32)
    } else {
        ordinal | (1 << 63) | (inline << 24)
    }
}

/// The fixups, sorted by address, that lie in a segment.
fn segment_fixups<'a>(fixups: &'a [Fixup], seg: &OutputSegment) -> &'a [Fixup] {
    let lo = fixups.partition_point(|f| f.addr < seg.cmd.vmaddr.get());
    let hi = fixups.partition_point(|f| f.addr < seg.cmd.vmaddr.get() + seg.cmd.vmsize.get());
    &fixups[lo..hi]
}

/// The pointer at a rebase holds the target address with its top byte
/// (high8), which the word carries apart. An authenticated rebase
/// instead uses all but the low 32 bits for the chain and signing data.
fn rebase_word<E: Target>(ctx: &Context<E>, f: &Fixup, val: u64, format: u16) -> Option<u64> {
    let base = ctx.mach_header.hdr.addr;
    let (target, bits, extra) = if E::ARM64E && f.auth != 0 {
        (val.wrapping_sub(base), 32, u64::from(f.auth) << 32)
    } else {
        let target_base = match format {
            DYLD_CHAINED_PTR_64 | DYLD_CHAINED_PTR_ARM64E => 0,
            _ => base,
        };
        let bits = if E::ARM64E { 43 } else { 36 };
        // Split off the top byte after computing the offset. A kernel
        // address may already have all the high bits set.
        let target = val.wrapping_sub(target_base);
        (target & 0x00ff_ffff_ffff_ffff, bits, (target >> 56) << bits)
    };
    (target >> bits == 0).then_some(target | extra)
}

/// Collects the fixups, sorted by address, and those of subsections at
/// an address no multiple of 8, as (subsection, address) pairs, for
/// check_pointer_alignment.
fn collect_fixups<E: Target>(ctx: &Context<E>) -> (Vec<Fixup>, Vec<(u32, u64)>) {
    // Every subsection's fixups are independent; collect them on all
    // cores and sort the union in parallel, as mold does.
    let unaligned = std::sync::Mutex::new(Vec::new());
    let mut fixups: Vec<Fixup> = ctx
        .isecs
        .par_iter()
        .enumerate()
        .filter(|(_, isec)| isec.is_emitted())
        .flat_map_iter(|(id, isec)| {
            let unaligned = &unaligned;
            let file = &ctx.objs[isec.file as usize];
            output_section::pointer_relocs(ctx, isec).filter_map(move |(addr, rel)| {
                let mut f = match rel.sym(file) {
                    Some(id)
                        if ctx.symbols[id].is_absolute(ctx)
                            && !ctx.symbols[id].binds_at_runtime(ctx) =>
                    {
                        return None;
                    }
                    Some(id)
                        if ctx.symbols[id].binds_at_runtime(ctx)
                            || ctx.symbols[id].binds_to_self(ctx)
                            || ctx.symbols[id].is_dtrace_pointer_target() =>
                    {
                        Fixup::bind(addr, id, rel.addend(file) as u64)
                    }
                    _ if rel.refers_to_tls(ctx, file) => return None,
                    _ => Fixup::rebase(addr),
                };
                f.auth = rel.auth::<E>(isec);
                // Clang emits a plain pointer for the first word of
                // each TLV descriptor, but calls it with BLRAAZ.
                if E::ARM64E
                    && f.auth == 0
                    && isec.hdr(file).section_type() == S_THREAD_LOCAL_VARIABLES
                    && (isec.offset() + rel.offset).is_multiple_of(24)
                {
                    f.auth = ARM64E_AUTH_TLV;
                }
                if !addr.is_multiple_of(8) {
                    unaligned.lock().unwrap().push((id as u32, addr));
                }
                Some(f)
            })
        })
        .collect();

    // dyld signs function pointers with the IA key and slot address.
    for (got, auth) in [(&ctx.got, 0), (&ctx.auth_got, ARM64E_AUTH_FUNCTION)] {
        for (i, &id) in got.got_syms.iter().enumerate() {
            if ctx.symbols[id].is_absolute(ctx) && !ctx.symbols[id].binds_at_runtime(ctx) {
                continue;
            }
            let slot = got.slot_addr(i);
            let mut f = if ctx.symbols[id].binds_at_runtime(ctx) {
                Fixup::bind(slot, id, 0)
            } else {
                Fixup::rebase(slot)
            };
            f.auth = auth;
            fixups.push(f);
        }
    }
    for i in 0..ctx.objc_stubs.symbols.len() + ctx.objc_stubs.extra_selrefs.len() {
        let slot = ctx.objc_stubs.selref_addr(ctx, i);
        fixups.push(Fixup::rebase(slot));
    }
    for (addr, r, auth) in data_blob_fields(ctx) {
        let mut f = if let Some(id) = r.import(ctx) {
            Fixup::bind(addr, id, 0)
        } else if r.addr(ctx) != 0 {
            Fixup::rebase(addr)
        } else {
            continue;
        };
        f.auth = auth;
        fixups.push(f);
    }
    // The pointers of an image nothing slides keep their addresses:
    // its chains hold only binds.
    if rebase_info::is_never_slid(ctx) {
        fixups.retain(|f| f.sym != NONE);
    }

    fixups.par_sort_unstable_by_key(|f| f.addr);
    (fixups, unaligned.into_inner().unwrap())
}

/// Checks the pointers of an image with classic dyld info as
/// check_pointer_alignment does.
pub fn check_classic_pointers<E: Target>(ctx: &Context<E>) {
    if E::ARM64E && ctx.args.static_link && !ctx.args.no_fixup_chains {
        // Without chains there is nowhere to record how to sign these
        // pointers. Diagnose only pointers in live subsections.
        if ctx
            .isecs
            .par_iter()
            .any(|s| s.is_emitted() && s.rels(&ctx.objs[s.file as usize]).iter().any(E::is_authrel))
        {
            let how = if ctx.args.pie { "with classic relocations" } else { "without fixups" };
            warn!("stripped authenticated pointers as image uses -preload or -static {how}");
        }
    }
    if ctx.args.unaligned_pointers != Treatment::Suppress {
        let (fixups, unaligned) = collect_fixups(ctx);
        check_pointer_alignment(ctx, &fixups, unaligned, false);
    }
}

/// Each pointer dyld fixes up should be 8-aligned, as the links of a
/// fixup chain are words. Reports the `unaligned` ones of subsections
/// (but text relocations, which report_text_relocs reports) as
/// -unaligned_pointers says: arm64 refuses them in chains. An x86-64
/// image laid out for chains gets classic dyld info instead, on any
/// unaligned fixup, saying so; its load commands grow by 16 bytes then,
/// which the header padding holds (see header_pad). Returns false for
/// that fallback.
fn check_pointer_alignment<E: Target>(
    ctx: &Context<E>,
    fixups: &[Fixup],
    mut unaligned: Vec<(u32, u64)>,
    chained: bool,
) -> bool {
    unaligned.retain(|&(_, addr)| !ctx.text_reloc_ranges.iter().any(|r| r.contains(&addr)));
    unaligned.sort_unstable_by_key(|&(_, addr)| addr);
    let fallback = chained
        && E::CPUTYPE == CPU_TYPE_X86_64
        && !ctx.args.without_dyld()
        && (!unaligned.is_empty() || fixups.iter().any(|f| !f.addr.is_multiple_of(8)));
    if fallback {
        warn!("disabling chained fixups because of unaligned pointers");
    }
    for (id, addr) in unaligned {
        let isec = &ctx.isecs[id as usize];
        let place = isec.location(ctx, (addr - isec.addr(ctx)) as u32);
        match ctx.args.unaligned_pointers {
            Treatment::Error => {
                error!("pointer not aligned at {addr:#x} in {place}");
                break;
            }
            Treatment::Warning => warn!("pointer not aligned at {addr:#x} in {place}"),
            Treatment::Suppress => break,
        }
    }
    !fallback
}
