//! MIPS O32 and N64.
//!
//! O32 uses REL relocations. The addend of a HI16 relocation is split
//! between two instructions, which may be far apart and even appear in
//! reverse order in the instruction stream. The order that matters is
//! the order of the relocation records. N64 has explicit addends.

use crate::arch::Target;
use crate::chunks::mips_reginfo;
use crate::context::Context;
use crate::elf::*;
use crate::input_files::ObjectFile;
use crate::input_sections::InputSection;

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
        let gp = ctx.syms.global_pointer.map_or(0, |id| ctx.symbols[id].value);
        let gp0 = mips_reginfo::gp0(ctx, isec.file);
        return a.wrapping_add(gp0.wrapping_sub(gp) as i64);
    }
    a
}
