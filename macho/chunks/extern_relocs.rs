//! This file creates the external relocations of LC_DYSYMTAB, the oldest
//! way to tell a loader where to put the addresses of symbols from other
//! images: one relocation record, in the object-file format, per pointer
//! slot or call that refers to an imported symbol.
//!
//! A kext (a kernel extension) uses them: kmutil, which links kexts with
//! the kernel, fills each such place with the address of a symbol from the
//! kernel or another kext, as dyld's binds do for a .dylib. The kext's
//! local relocations (see local_relocs.rs) slide everything else. On
//! x86-64, a kext calls an imported function directly, without a stub, so
//! the call gets an external relocation too. An image with legacy LINKEDIT
//! (for macOS before 10.6; see Args::legacy_linkedit) also has dyld bind
//! its pointers in data by external relocations, while dyld binds its GOT
//! slots and lazy pointers through the indirect symbol table (see
//! indirect_symtab.rs).

use crate::arch::Target;
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::macho::*;
use crate::symbol::SymbolId;

#[derive(Debug)]
pub struct ExternRelocsSection {
    pub hdr: ChunkHeader,
    /// The places, each with its symbol and whether it is an x86-64
    /// call, which calls an import directly.
    pub relocs: Vec<(u64, SymbolId, bool)>,
}

impl ExternRelocsSection {
    pub fn new() -> Self {
        let mut hdr = ChunkHeader::linkedit();
        hdr.p2align = 3;
        Self { hdr, relocs: Vec::new() }
    }
}

impl Default for ExternRelocsSection {
    fn default() -> Self {
        Self::new()
    }
}

/// Collects the GOT slots and data pointers that hold an import's
/// address, and the calls to one (on x86-64, which has no stubs for a
/// kext), and sizes the table. In legacy LINKEDIT, the data pointers
/// dyld binds (see Symbol::binds_pointer).
pub fn construct<E: Target>(ctx: &mut Context<E>) {
    let got = &ctx.got;
    let mut vec: Vec<(u64, SymbolId, bool)> = Vec::new();
    if !ctx.args.legacy_linkedit {
        vec.extend(
            (got.got_syms.iter().enumerate())
                .filter(|&(_, &id)| ctx.symbols[id].is_imported())
                .map(|(i, &id)| (got.slot_addr(i), id, false)),
        );
    }
    let binds = |id: SymbolId| match ctx.args.legacy_linkedit {
        true => ctx.symbols[id].binds_pointer(ctx),
        false => ctx.symbols[id].is_imported(),
    };
    for isec in ctx.isecs.iter() {
        if !isec.is_emitted() {
            continue;
        }
        let Some(chunk) = isec.output_section() else {
            continue;
        };
        let base = ctx.chunk_header(chunk).addr + isec.offset() as u64;
        let file = &ctx.objs[isec.file as usize];
        for rel in isec.rels(file) {
            let Some(id) = rel.sym(file) else {
                continue;
            };
            if !binds(id) || rel.is_subtracted() {
                continue;
            }
            let pointer = E::is_absrel(rel);
            let call = rel.is_func_call::<E>() && ctx.symbols[id].stub_idx(&ctx.symbols).is_none();
            if pointer || call {
                vec.push((base + rel.offset as u64, id, call));
            }
        }
    }
    ctx.extern_relocs.hdr.size = (vec.len() * size_of::<MachRel>()) as u64;
    ctx.extern_relocs.relocs = vec;
}

/// Writes the records once the symbol table is numbered, in ld-prime's
/// order: the pointers, then the calls, each by symbol and address. An
/// address counts from the start of a kext, and in legacy LINKEDIT as
/// a local relocation's does.
pub fn write<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    let index = |id: SymbolId| ctx.symtab.output_sym_indices[id as usize];
    let mut relocs: Vec<(bool, u32, u64)> =
        ctx.extern_relocs.relocs.iter().map(|&(addr, id, call)| (call, index(id), addr)).collect();
    relocs.sort_unstable();
    let base = match ctx.args.legacy_linkedit {
        true => crate::chunks::local_relocs::relocation_base(ctx),
        false => ctx.mach_header.hdr.addr,
    };
    let mut off = ctx.extern_relocs.hdr.fileoff as usize;
    for (call, sym, addr) in relocs {
        // A pointer: 8-byte UNSIGNED. A call: 4-byte pc-relative
        // BRANCH (x86-64's).
        let bits = if call {
            sym | (1 << 24) | (2 << 25) | (1 << 27) | (u32::from(X86_64_RELOC_BRANCH) << 28)
        } else {
            sym | (3 << 25) | (1 << 27) | (u32::from(E::RELOC_UNSIGNED) << 28)
        };
        let rel =
            MachRel { offset: U32::new(addr.wrapping_sub(base) as u32), bits: U32::new(bits) };
        rel.write(&mut buf[off..]);
        off += size_of::<MachRel>();
    }
}
