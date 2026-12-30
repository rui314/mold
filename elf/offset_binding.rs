//! With `--bind-by-offset`, a shared library exports a base symbol at
//! the start of the first allocated section with a nonzero address.
//! If foo is 0x120 bytes past the base, we can express a reference to
//! foo as the base plus 0x120. The dynamic linker can then reuse one
//! symbol lookup for many relocations.
//!
//! Two builds of a library can have the same SONAME but place foo at
//! different offsets. We name the base `.<SONAME>.<ID>`, where the ID
//! is derived from the library's build ID. If only the wrong build is
//! loaded, the dynamic linker reports the missing base symbol.
//!
//! We normally compute the build ID by hashing the output file, so
//! we have to lay out .dynsym before we know the final name. We use
//! a fixed-length placeholder and choose the last eight letters of
//! the final name to preserve its GNU hash. This keeps the symbol in
//! the same bucket and leaves .gnu.hash unchanged. The SysV hash table
//! uses explicit links, so we can insert the base symbol later.

use mold_common::mem::leak_bytes;

use crate::arch::Target;
use crate::chunks::{gnu_hash::djb_hash, hash};
use crate::context::Context;
use crate::elf::*;

// Use the same amount of space for all build IDs, including short or
// user-supplied IDs. The last eight characters keep the GNU hash fixed.
const PLACEHOLDER: &[u8; 32] = b"000000000000000000000000aaaaaaaa";

pub fn base_name(soname: &[u8]) -> Vec<u8> {
    [b".", soname, b".", PLACEHOLDER].concat()
}

fn identifier(build_id: &[u8]) -> [u8; 32] {
    // Hash the whole ID so that differences even in the last byte matter.
    // Encode the first 120 bits in lowercase base32hex.
    const BASE32: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
    let hash = blake3::hash(build_id);
    let mut bits = u128::from_be_bytes(hash.as_bytes()[..16].try_into().unwrap());
    let mut id = *PLACEHOLDER;
    for c in &mut id[..24] {
        *c = BASE32[(bits >> (u128::BITS - 5)) as usize];
        bits <<= 5;
    }

    // .dynsym is already sorted by GNU hash bucket. Preserve the full
    // hash so that neither the chains nor the Bloom filter need updating.
    let delta = djb_hash(PLACEHOLDER).wrapping_sub(djb_hash(&id));
    id[24..].copy_from_slice(&hash_suffix(delta));
    debug_assert_eq!(djb_hash(&id), djb_hash(PLACEHOLDER));
    id
}

// Replacing aaaaaaaa with eight letters adds their base-33 value to
// the GNU hash, with a = 0, b = 1, etc. We can add multiples of 2^32
// to delta to avoid digits above z. Exhaustively checking all u32
// values shows that 44 additions suffice (3.81 candidates on average).
fn hash_suffix(delta: u32) -> [u8; 8] {
    'next: for k in 0..=44u64 {
        let mut n = u64::from(delta) + (k << 32);
        let mut suffix = [0; 8];
        for c in suffix.iter_mut().rev() {
            let digit = (n % 33) as u8;
            if digit >= 26 {
                continue 'next;
            }
            *c = b'a' + digit;
            n /= 33;
        }
        return suffix;
    }
    unreachable!()
}

// Once the build ID is known, replace the placeholder in .dynstr and
// .strtab. A separate debug file gets its .strtab later.
pub fn finish<E: Target>(ctx: &mut Context<E>, buf: &mut [u8], build_id: &[u8]) {
    let sym = &ctx.symbols[ctx.syms.dso_base.unwrap()];
    let idx = sym.dynsym_idx(&ctx.symbols).unwrap() as usize;
    let entry = &mut ctx.dynsym.dynstr_entries[idx];
    let mut name = entry.name.to_vec();
    let start = name.len() - PLACEHOLDER.len();
    name[start..].copy_from_slice(&identifier(build_id));
    entry.name = leak_bytes(name);
    let offset = (ctx.dynstr.hdr.shdr.sh_offset.get() + entry.offset) as usize;
    buf[offset..offset + entry.name.len()].copy_from_slice(entry.name);

    if let Some(hash) = &ctx.hash {
        let offset = hash.shdr.sh_offset.get() as usize;
        hash::insert::<E>(&mut buf[offset..], ctx.dynsym.symbols.len(), idx, entry.name);
    }
    if ctx.gnu_debuglink.is_none() {
        update_strtab(ctx, buf);
    }
}

pub fn update_strtab<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    let Some(id) = ctx.syms.dso_base else { return };
    let sym = &ctx.symbols[id];
    if !sym.is_in_symtab(ctx) {
        return;
    }
    let idx = sym.dynsym_idx(&ctx.symbols).unwrap() as usize;
    let name = ctx.dynsym.dynstr_entries[idx].name;
    let offset = ctx.symtab.shdr.sh_offset.get() as usize
        + sym.output_sym_idx(ctx) as usize * size_of::<ElfSym<E>>();
    let esym = ElfSym::<E>::parse(&buf[offset..]);
    let pos = ctx.strtab.shdr.sh_offset.get() as usize + esym.st_name() as usize;
    buf[pos..pos + name.len()].copy_from_slice(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_uses_base32hex() {
        let id = identifier(b"abc");
        assert_eq!(&id[..24], b"cgrr7b1o8p8j7vtm7dqieekd");
        assert_eq!(djb_hash(&id), djb_hash(PLACEHOLDER));
    }

    #[test]
    fn suffix_adjusts_gnu_hash() {
        // 0xade9d9e0 needs all 44 additions.
        for delta in [0, 1, 25, 26, 32, 33, 0xade9d9e0, u32::MAX] {
            let suffix = hash_suffix(delta);
            assert!(suffix.iter().all(u8::is_ascii_lowercase));
            assert_eq!(djb_hash(&suffix).wrapping_sub(djb_hash(&PLACEHOLDER[24..])), delta);
        }
    }
}
