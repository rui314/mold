//! `.rld_map`, a single writable word in a dynamically linked MIPS executable.
//!
//! At startup the dynamic linker stores a pointer to its `r_debug` structure
//! here. A debugger follows that pointer to find the list of loaded shared
//! objects. This lets the dynamic linker publish the pointer even when
//! `.dynamic` is read-only.
//!
//! `DT_MIPS_RLD_MAP_REL` gives the displacement from the dynamic entry
//! itself to this word. In a non-PIE we also emit the older absolute
//! address in `DT_MIPS_RLD_MAP`. See [`super::dynamic`].

use crate::arch::Target;
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::elf::*;

pub fn new_header<E: Target>() -> ChunkHeader<E> {
    let mut hdr = ChunkHeader::<E>::new(".rld_map", SHT_PROGBITS, (SHF_ALLOC | SHF_WRITE) as u64);
    hdr.shdr.sh_addralign.set(E::WORD_SIZE as u64);
    hdr.shdr.sh_size.set(E::WORD_SIZE as u64);
    hdr
}

pub fn copy_buf<E: Target>(_ctx: &Context<E>, buf: &mut [u8]) {
    buf.fill(0);
}
