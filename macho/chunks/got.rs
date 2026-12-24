//! This file creates the GOT, which works as on ELF (see mold's
//! elf/chunks/got.rs): a pointer slot per symbol that code loads addresses
//! from. It is __got in __DATA_CONST, which dyld makes read-only once it
//! has fixed up the pointers, like ELF's RELRO, or in __DATA. dyld fills in
//! the slots of imported symbols, by binds or chained fixups (see
//! bind_info.rs and chained_fixups.rs); the slots of symbols defined in the
//! image hold their addresses and get rebases. Each slot also has an entry
//! in the indirect symbol table (see indirect_symtab.rs). When functions
//! aren't bound lazily, the stubs jump through their GOT slots (see
//! stubs.rs).

use crate::arch::Target;
use crate::chunks::split_info::{Entry, Places, push};
use crate::chunks::{ChunkHeader, ChunkId};
use crate::context::Context;
use crate::input_files::add_synthetic_section;
use crate::input_sections::InputSection;
use crate::macho::*;
use crate::symbol::SymbolId;

/// The global offset table: pointers to symbols, bound by dyld for
/// imported ones.
#[derive(Debug)]
pub struct GotSection {
    pub hdr: ChunkHeader,
    /// Symbols with a __got slot, in slot order.
    pub got_syms: Vec<SymbolId>,
    /// The subsections standing for the GOT entries of the classes whose
    /// __objc_classrefs slots stay when the slots fold into __got (see
    /// objc::fold_objc_classrefs), with the classes.
    pub stand_ins: Vec<(u32, SymbolId)>,
}

impl GotSection {
    pub fn new(name: &'static [u8]) -> Self {
        let mut hdr = ChunkHeader::new(b"__DATA", name);
        hdr.flags = S_NON_LAZY_SYMBOL_POINTERS;
        hdr.p2align = 3;
        Self { hdr, got_syms: Vec::new(), stand_ins: Vec::new() }
    }

    pub fn slot_addr(&self, i: usize) -> u64 {
        self.hdr.addr + i as u64 * 8
    }
}

/// Allocate a pointer for an indirect call. On arm64e dyld signs it
/// with its slot address, independently of any ordinary GOT loads.
pub fn add_function_got_symbol<E: Target>(ctx: &mut Context<E>, id: SymbolId) {
    if !E::ARM64E {
        return add_got_symbol(ctx, id);
    }
    let aux = ctx.symbols.aux_mut(id);
    if aux.auth_got_idx == crate::symbol::NO_IDX {
        aux.auth_got_idx = ctx.auth_got.got_syms.len() as u32;
        ctx.auth_got.got_syms.push(id);
    }
}

/// Gives a symbol a __got slot, unless it has one.
pub fn add_got_symbol<E: Target>(ctx: &mut Context<E>, id: SymbolId) {
    if !ctx.symbols[id].has_got(&ctx.symbols) {
        ctx.symbols.aux_mut(id).got_idx = ctx.got.got_syms.len() as u32;
        ctx.got.got_syms.push(id);
    }
}

/// Replaces the class reference slots that stay (see
/// objc::fold_objc_classrefs), each with its class, by stand-ins for
/// the classes' GOT entries: subsections of a synthetic __got section,
/// placed at the entries once passes::scan_relocations has made them
/// (see update_shdr), so that what refers to a slot reads its class's
/// entry. A stand-in is not alive: the GOT chunk writes the entry, and
/// the slot's local symbol is not emitted.
pub(crate) fn add_classref_stand_ins<E: Target>(ctx: &mut Context<E>, kept: Vec<(u32, SymbolId)>) {
    if kept.is_empty() {
        return;
    }
    let hdr = MachSection {
        sectname: bytes_to_name(b"__got"),
        segname: bytes_to_name(b"__DATA"),
        p2align: U32::new(3),
        flags: U32::new(S_NON_LAZY_SYMBOL_POINTERS),
        ..Default::default()
    };
    let (file, shndx) = add_synthetic_section(ctx, hdr);
    for (slot, class) in kept {
        ctx.isecs.push(InputSection {
            output_section: ChunkId::Got.pack(),
            flags: InputSection::flags_dead(),
            ..InputSection::new(file, shndx, 3, 8, &[])
        });
        let stand_in = (ctx.isecs.len() - 1) as u32;
        ctx.isecs[slot as usize].replacement = stand_in;
        ctx.got.stand_ins.push((stand_in, class));
    }
}

pub fn update_shdr<E: Target>(ctx: &mut Context<E>) {
    let seg = crate::chunks::data_seg(ctx);
    // A kext without chains has plain data here (indexed into the indirect
    // symbol table all the same), and so are a -static image's, but for
    // a PIE's - one that has an indirect symbol table.
    let plain = (ctx.args.is_kext() && !ctx.use_chained_fixups())
        || (ctx.args.static_link && !ctx.args.pie);
    let flags = if plain { S_REGULAR } else { S_NON_LAZY_SYMBOL_POINTERS };
    for got in [&mut ctx.got, &mut ctx.auth_got] {
        got.hdr.size = got.got_syms.len() as u64 * 8;
        got.hdr.segname = seg;
        got.hdr.flags = flags;
    }
    if E::ARM64E && ctx.args.shared_region && !ctx.args.is_kernel_or_kext() {
        ctx.auth_got.hdr.segname = if ctx.args.data_const { b"__AUTH_CONST" } else { b"__AUTH" };
    }
    // The stand-ins for the __objc_classrefs slots that stay go at their
    // classes' entries (see objc::fold_objc_classrefs).
    for i in 0..ctx.got.stand_ins.len() {
        let (stand_in, class) = ctx.got.stand_ins[i];
        ctx.isecs[stand_in as usize]
            .set_offset(ctx.symbols[class].got_idx(&ctx.symbols).unwrap() * 8);
    }
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, got: &GotSection, buf: &mut [u8]) {
    // Slots for imported symbols stay zero; dyld fills them via
    // the bind stream. Legacy LINKEDIT's slot of an interposable
    // export, which dyld binds by name too, starts out with its
    // address all the same, as ld-prime writes it.
    let binds = |id: crate::symbol::SymbolId| match ctx.args.legacy_linkedit {
        true => ctx.symbols[id].is_imported(),
        false => ctx.symbols[id].binds_as_import(ctx),
    };
    for (i, &id) in got.got_syms.iter().enumerate() {
        if !binds(id) {
            buf[i * 8..i * 8 + 8].copy_from_slice(&ctx.symbols[id].addr(ctx).to_le_bytes());
        }
    }
}

/// The GOT slots that hold local addresses, for the loader to slide
/// (see rebase_info::rebase_locations). (Legacy LINKEDIT's dyld slides
/// those the indirect symbol table marks local itself, and binds the
/// others by name.)
pub fn rebase_locations<E: Target>(ctx: &Context<E>, locs: &mut Vec<u64>) {
    if !ctx.args.legacy_linkedit {
        for (i, &id) in ctx.got.got_syms.iter().enumerate() {
            let sym = &ctx.symbols[id];
            if !sym.binds_as_import(ctx) && !sym.is_absolute(ctx) {
                locs.push(ctx.got.slot_addr(i));
            }
        }
    }
}

/// The GOT slots' references to the symbols of this image they hold,
/// for LC_SEGMENT_SPLIT_INFO.
pub(crate) fn split_info_entries<E: Target>(p: &Places<'_, E>, out: &mut Vec<Entry>) {
    for (chunk, got) in [(ChunkId::Got, &p.ctx.got), (ChunkId::AuthGot, &p.ctx.auth_got)] {
        for (i, &id) in got.got_syms.iter().enumerate() {
            let slot = p.chunk_addr(chunk, got.slot_addr(i));
            push(out, slot, DYLD_CACHE_ADJ_V2_POINTER_64, p.own_sym(id));
        }
    }
}
