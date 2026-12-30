//! `.hash`, the ELF hash table for dynamic symbol lookup.

use crate::arch::{Family, Target};
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::elf::*;

// The hash function for .hash.
pub fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &c in name {
        h = (h << 4).wrapping_add(c as u32);
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

// .hash contains an on-disk hash table for .dynsym so that the runtime
// can look up a symbol name quickly without scanning all entries in
// .dynsym.
//
// Quickly identifying whether or not a .dynsym contains a given symbol is
// especially important for ELF because of the dynamic symbol lookup rule
// for ELF. In ELF, a dynamic symbol is not looked up in a specific
// library but in all the ELF files loaded into memory. Therefore,
// minimizing the cost of each dynamic symbol lookup is important.
pub fn new_header<E: Target>() -> ChunkHeader<E> {
    let mut hdr = ChunkHeader::<E>::new(".hash", SHT_HASH, SHF_ALLOC as u64);
    // Even though u32 should suffice as an entry size for all targets,
    // s390x uses u64. It looks like a spec bug, but we need to follow
    // suit for the sake of binary compatibility.
    let entry = entry_size::<E>() as u64;
    hdr.shdr.sh_entsize.set(entry);
    hdr.shdr.sh_addralign.set(entry);
    hdr
}

pub fn entry_size<E: Target>() -> usize {
    if E::FAMILY == Family::S390x { 8 } else { 4 }
}

pub fn update_shdr<E: Target>(ctx: &mut Context<E>) {
    if ctx.dynsym.symbols.is_empty() {
        return;
    }
    let entry = entry_size::<E>() as u64;
    let num_slots = ctx.dynsym.symbols.len() as u64;
    let hash = ctx.hash.as_mut().unwrap();
    hash.shdr.sh_size.set(entry * 2 + num_slots * entry * 2);
    hash.shdr.sh_link.set(ctx.dynsym.hdr.shndx);
}

fn write<E: Target>(buf: &mut [u8], i: usize, v: u32) {
    if entry_size::<E>() == 8 {
        E::write_u64(&mut buf[i * 8..], v as u64);
    } else {
        E::write_u32(&mut buf[i * 4..], v);
    }
}

pub fn insert<E: Target>(buf: &mut [u8], n: usize, i: usize, name: &[u8]) {
    let bucket = 2 + elf_hash(name) as usize % n;
    let head = if entry_size::<E>() == 8 {
        E::read_u64(&buf[bucket * 8..]) as u32
    } else {
        E::read_u32(&buf[bucket * 4..])
    };
    write::<E>(buf, 2 + n + i, head);
    write::<E>(buf, bucket, i as u32);
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    buf.fill(0);
    let n = ctx.dynsym.symbols.len();
    write::<E>(buf, 0, n as u32);
    write::<E>(buf, 1, n as u32);

    // The base symbol gets its final name after computing the build ID.
    for (i, &id) in ctx.dynsym.symbols.iter().enumerate().skip(1) {
        if id != ctx.syms.dso_base {
            insert::<E>(buf, n, i, ctx.dynsym.dynstr_entries[i].name);
        }
    }
}
