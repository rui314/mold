//! `.text.la25`, stubs for calls from non-PIC code to MIPS PIC functions.
//!
//! A PIC function expects the caller to put the function's address in
//! register `$25` (`$t9`). The callee adds a link-time constant to it to
//! compute `$gp`, its base register for GOT accesses. A PIC caller normally
//! loads the callee's address from the GOT into `$25` and calls through it.
//!
//! A direct `jal foo` in non-PIC code leaves `$25` untouched. If `foo` is
//! a PIC function, we redirect the call to a stub that loads the address
//! of `foo` into `$25` (hence "LA25") and jumps to it, preserving the
//! return address. Function pointers still point to `foo` itself.
//!
//! A PLT entry does much the same thing for an imported function, except
//! that it loads the address from a `.got.plt` slot filled by the loader.

use crate::arch::Target;
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::elf::*;
use crate::symbol::SymbolId;

#[derive(Debug)]
pub struct MipsLa25Section<E: Target> {
    pub hdr: ChunkHeader<E>,
    symbols: Vec<SymbolId>,
}

pub fn new<E: Target>() -> MipsLa25Section<E> {
    let mut hdr =
        ChunkHeader::<E>::new(".text.la25", SHT_PROGBITS, (SHF_ALLOC | SHF_EXECINSTR) as u64);
    hdr.shdr.sh_addralign.set(4);
    MipsLa25Section { hdr, symbols: Vec::new() }
}

pub fn entry_size<E: Target>() -> u64 {
    if E::IS_64 { 32 } else { 16 }
}

pub fn add_symbol<E: Target>(ctx: &mut Context<E>, id: SymbolId) {
    debug_assert!(!ctx.symbols[id].has_la25(&ctx.symbols));
    let sec = ctx.mips_la25.as_mut().unwrap();
    let idx = sec.symbols.len() as u32;
    assert_ne!(idx, u32::MAX);
    ctx.symbols.aux_mut(id).la25_idx = idx;
    sec.symbols.push(id);
    sec.hdr.shdr.sh_size.set(sec.symbols.len() as u64 * entry_size::<E>());
}

/// An LA25 stub uses ORI to fill in the low bits of the address in $25.
/// A PLT entry uses LW or LD to load $25 from a .got.plt slot. These
/// loads sign-extend their displacement, so round the upper part of
/// the slot address up if bit 15 is set.
pub fn write_stub<E: Target>(buf: &mut [u8], addr: u64, indirect: bool) {
    let base = if indirect { addr.wrapping_add(0x8000) } else { addr };
    let part = |shift: u32| (base >> shift) as u16 as u32;
    let off = if E::IS_64 {
        E::write_u32(buf, 0x3c19_0000 | part(48)); // lui $25, base[63:48]
        E::write_u32(&mut buf[4..], 0x3739_0000 | part(32)); // ori $25, $25, base[47:32]
        E::write_u32(&mut buf[8..], 0x0019_cc38); // dsll $25, $25, 16
        E::write_u32(&mut buf[12..], 0x3739_0000 | part(16)); // ori $25, $25, base[31:16]
        E::write_u32(&mut buf[16..], 0x0019_cc38); // dsll $25, $25, 16
        20
    } else {
        E::write_u32(buf, 0x3c19_0000 | part(16)); // lui $25, base[31:16]
        4
    };

    let op = if !indirect {
        0x3739_0000 // ori $25, $25, lo
    } else if E::IS_64 {
        0xdf39_0000 // ld $25, lo($25)
    } else {
        0x8f39_0000 // lw $25, lo($25)
    };
    E::write_u32(&mut buf[off..], op | (addr as u32 & 0xffff));
    // Discard the link address so the callee returns to the original caller.
    E::write_u32(&mut buf[off + 4..], 0x0320_0009); // jalr $zero, $25
    E::write_u32(&mut buf[off + 8..], 0); // nop
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    let sec = ctx.mips_la25.as_ref().unwrap();
    for (i, &id) in sec.symbols.iter().enumerate() {
        let off = i * entry_size::<E>() as usize;
        write_stub::<E>(&mut buf[off..], ctx.symbols[id].addr(ctx), false);
    }
}
