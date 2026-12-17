//! `.strtab`, names of non-dynamic symbols.

use crate::arch::{Family, Target};
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::elf::*;

// .strtab is referenced by .symtab and contains symbol names. Note that
// .strtab is not needed at runtime; one can remove the section from an
// ELF file without breaking it. Strings that the runtime accesses are
// stored in .dynstr.
pub fn new_header<E: Target>() -> ChunkHeader<E> {
    ChunkHeader::<E>::new(".strtab", SHT_STRTAB, 0)
}

// Offsets in .strtab for ARM32 mapping symbols
pub const ARM: u32 = 1;
pub const THUMB: u32 = 4;
pub const DATA: u32 = 7;

pub fn update_shdr<E: Target>(ctx: &mut Context<E>) {
    let mut offset = 1u64;

    // ARM32 uses $a, $t and $d mapping symbols to mark the beginning of
    // ARM, Thumb and data in text, respectively. These symbols don't
    // affect the correctness of the program but help disassemblers
    // disassemble machine code appropriately.
    if E::FAMILY == Family::Arm32 && !ctx.args.strip_all {
        offset += b"$a\0$t\0$d\0".len() as u64;
    }

    for i in 0..ctx.chunks.len() {
        let id = ctx.chunks[i];
        let hdr = ctx.chunk_header_mut(id);
        hdr.strtab_offset = offset;
        offset += hdr.strtab_size;
    }
    for file in &mut ctx.objs {
        file.base.strtab_offset = offset;
        offset += file.base.strtab_size;
    }
    for file in &mut ctx.dsos {
        file.base.strtab_offset = offset;
        offset += file.base.strtab_size;
    }

    // Once .strtab has a section index, keep its initial null byte even
    // if removing thunks eliminated the last name.
    let size = if offset == 1 && ctx.strtab.shndx == 0 { 0 } else { offset };
    ctx.strtab.shdr.sh_size.set(size);
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    buf[0] = 0;
    if E::FAMILY == Family::Arm32 && !ctx.args.strip_all {
        buf[1..10].copy_from_slice(b"$a\0$t\0$d\0");
    }
}
