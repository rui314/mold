//! MIPS O32 and N64.
//!
//! The MIPS psABIs are in a sad state due to a lack of ownership. The
//! last major Unix vendor in the MIPS market was Silicon Graphics, whose
//! heyday was already over by the late 1990s. In 1998, even SGI announced
//! plans to switch to Intel processors.
//!
//! MIPS has lived on in routers and other embedded systems, and the MIPS
//! business has changed hands several times since then, but nobody seems
//! to have taken responsibility for maintaining the Unix psABIs.
//!
//! The last published O32 psABI dates back to 1996. The ABI has evolved
//! since then, but to find out what the ABI actually is today, we often
//! have to read the source code of GCC, binutils and glibc.
//!
//! In some respects, the MIPS ABIs are still stuck in the 1990s. In
//! particular, compilers still generate PIC code by default under the
//! assumption that the entire GOT is accessible from `$gp` with a signed
//! 16-bit displacement. This allows the compiler to load an address from
//! the GOT with a single instruction. Apparently, 64 KiB was considered
//! large enough for a GOT. Even when pointers doubled in size, the
//! displacement remained 16 bits, effectively halving the number of
//! addressable entries.
//!
//! If the GOT grows too large, it is the linker's responsibility to split
//! it into multiple GOTs, assign different `$gp` values to different
//! input files and replicate GOT entries as necessary. This complicates
//! the linker quite a bit just to save a couple of instructions on the
//! compiler side.
//!
//! SGI's 1996 MIPSpro manual already describes this workaround under the
//! name `-multigot`. Thirty years later, here we are implementing the
//! same workaround.
//!
//! A PIC function normally computes `$gp` from its entry address in `$25`,
//! then loads GOT entries using signed 16-bit offsets. A call through
//! the GOT loads the callee's address into `$25` before jumping to it.
//!
//! An input file can use a different GOT from the file that defines the
//! symbol. Both the GOT allocator and the relocation writer use `got_key`
//! to identify the entry. The section containing the reference determines
//! which GOT to look it up in. See `elf/chunks/mips_got.rs`.
//!
//! O32 uses REL relocations. The addend of a HI16 relocation is split
//! between two instructions, which may be far apart and even appear in
//! reverse order in the instruction stream. The order that matters is the
//! order of the relocation records. N64 has explicit addends.

use crate::arch::Target;
use crate::chunks::mips_got::GotKey;
use crate::chunks::{mips_got, mips_reginfo};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::ObjectFile;
use crate::input_sections::InputSection;
use crate::symbol::Symbol;

/// The binding in the input file determines the meaning of GOT16.
/// A dummy symbol for a mergeable section replaces a local section symbol.
#[inline]
fn is_local<E: Target>(file: &ObjectFile<E>, rel: &ElfRel<E>) -> bool {
    let i = rel.r_sym() as usize;
    i < file.base.first_global || i >= file.base.elf_syms.len()
}

/// Decode the O32 addend of `rels[0]`. For a high half, also return the
/// index of its low half in `rels`. When merging strings or constants,
/// we redirect both halves to the same fragment.
///
/// The low immediate is signed. For example, the assembler encodes an
/// addend of 0x18000 as a high half of 2 and a low half of -0x8000.
/// Adding the symbol value can carry into the high half, so we need
/// the full addend even when applying just HI16.
pub(crate) fn implicit_addend<E: Target>(
    contents: &[u8],
    rels: &[ElfRel<E>],
    local: bool,
) -> (i64, Option<usize>) {
    let hi = &rels[0];
    let a = E::get_addend(&contents[hi.r_offset() as usize..], hi);
    let low_type = match hi.r_type() {
        R_MIPS_HI16 => R_MIPS_LO16,
        R_MIPS_GOT16 if local => R_MIPS_LO16,
        // get_addend treats GOT16 as a high half. For a global symbol
        // the same field holds the entire unsigned addend.
        R_MIPS_GOT16 => return ((a >> 16) as u16 as i64, None),
        R_MIPS_PCHI16 => R_MIPS_PCLO16,
        R_MIPS_TLS_DTPREL_HI16 => R_MIPS_TLS_DTPREL_LO16,
        R_MIPS_TLS_TPREL_HI16 => R_MIPS_TLS_TPREL_LO16,
        _ => return (a, None),
    };
    // The assembler puts the matching LO16 after HI16 in the relocation
    // table. Several HI16s may share the same LO16. Searching forward
    // from each high half handles both cases without a pairing table.
    for (i, lo) in rels.iter().enumerate().skip(1) {
        if lo.r_type() == low_type && lo.r_sym() == hi.r_sym() {
            let mut b = E::get_addend(&contents[lo.r_offset() as usize..], lo);
            if low_type == R_MIPS_PCLO16 {
                // Recover the low bits relative to the PC of the high half.
                b = (b + hi.r_offset() as i64 - lo.r_offset() as i64) as i16 as i64;
            }
            return ((a + b) as i32 as i64, Some(i));
        }
    }
    // GCC can leave an unpaired high half after dead code elimination.
    (a, None)
}

// Like InputSection::rel_addend, but also read the matching low half
// when the addend is split across two instructions.
#[inline]
fn full_addend<E: Target>(ctx: &Context<E>, isec: &InputSection<E>, rels: &[ElfRel<E>]) -> i64 {
    let rel = &rels[0];
    if E::IS_RELA {
        return rel.r_addend();
    }
    let file = &ctx.objs[isec.file.index()];
    let (a, _) = implicit_addend::<E>(isec.contents(), rels, is_local(file, rel));
    // A jump to a section uses an unsigned offset within that section.
    if rel.r_type() == R_MIPS_26
        && ctx.symbols[file.base.symbols[rel.r_sym() as usize]].st_type() == STT_SECTION
    {
        return a & 0x0fff_ffff;
    }
    a
}

/// A local GP-relative addend is relative to the GP recorded in the input
/// object. Rebase it to the GP recorded in the output (-r uses zero).
pub(crate) fn output_addend<E: Target>(
    ctx: &Context<E>,
    isec: &InputSection<E>,
    rels: &[ElfRel<E>],
) -> i64 {
    let rel = &rels[0];
    // Global symbols keep their original fields, including unpaired GOT16.
    if !is_local(&ctx.objs[isec.file.index()], rel) {
        return isec.rel_addend(rel);
    }
    let a = full_addend(ctx, isec, rels);
    if matches!(rel.r_type() & 0xff, R_MIPS_GPREL16 | R_MIPS_GPREL32 | R_MIPS_LITERAL) {
        let gp = if ctx.args.relocatable { 0 } else { mips_got::gp(ctx) };
        let gp0 = mips_reginfo::gp0(ctx, isec.file);
        return a.wrapping_add(gp0.wrapping_sub(gp) as i64);
    }
    a
}

// A copy relocation or a canonical PLT entry gives an imported symbol
// an address in the executable. GOT references must use that address
// too, so that pointers to the same symbol compare equal.
pub(crate) fn dynamic(sym: &Symbol) -> bool {
    sym.is_imported() && !sym.has_copyrel() && !sym.is_canonical()
}

// Return the GOT entry needed by rels[0], if any. The bool tells the
// allocator whether the displacement from $gp must fit in 16 bits.
// For example, GOT_DISP and a GOT_HI16/GOT_LO16 pair for the same
// address share an entry, but only GOT_DISP constrains its placement.
pub(crate) fn got_key<E: Target>(
    ctx: &Context<E>,
    isec: &InputSection<E>,
    rels: &[ElfRel<E>],
) -> Option<(GotKey, bool)> {
    let file = &ctx.objs[isec.file.index()];
    let rel = &rels[0];
    let id = || file.base.symbols[rel.r_sym() as usize];
    let addend = || full_addend(ctx, isec, rels);
    Some(match rel.r_type() {
        // A local GOT16 is paired with LO16. The input binding determines
        // whether the assembler emitted this pair, even for a global
        // symbol that the linker subsequently makes local.
        R_MIPS_GOT16 if is_local(file, rel) => (GotKey::PageRef(id(), addend()), true),
        // For a preemptible symbol we cannot round its address at link
        // time. Load its full address and leave the addend for GOT_OFST.
        R_MIPS_GOT_PAGE if dynamic(&ctx.symbols[id()]) => (GotKey::Addr(id(), 0), true),
        R_MIPS_GOT_PAGE => (GotKey::PageRef(id(), addend()), true),
        R_MIPS_GOT16 | R_MIPS_GOT_DISP | R_MIPS_CALL16 => (GotKey::Addr(id(), addend()), true),
        R_MIPS_GOT_HI16 | R_MIPS_GOT_LO16 | R_MIPS_CALL_HI16 | R_MIPS_CALL_LO16 => {
            (GotKey::Addr(id(), addend()), false)
        }
        R_MIPS_TLS_GD => (GotKey::TlsGd(id()), true),
        R_MIPS_TLS_LDM => (GotKey::TlsLd, true),
        R_MIPS_TLS_GOTTPREL => (GotKey::GotTp(id()), true),
        _ => return None,
    })
}
