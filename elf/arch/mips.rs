//! MIPS O32, N32 and N64.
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
//! A PIC function normally computes `$gp` from its entry address in
//! `$25`, then loads GOT entries using signed 16-bit offsets. A call
//! through the GOT loads the callee's address into `$25` before jumping
//! to it. For direct calls from non-PIC code, `mips_la25` supplies a stub
//! that sets `$25` on the caller's behalf.
//!
//! An input file can use a different GOT from the file that defines the
//! symbol. Both the GOT allocator and the relocation writer use `got_key`
//! to identify the entry. The section containing the reference determines
//! which GOT to look it up in. See `elf/chunks/mips_got.rs`.
//!
//! O32 uses REL relocations. The addend of a HI16 relocation is split
//! between two instructions, which may be far apart and even appear in
//! reverse order in the instruction stream. The order that matters is the
//! order of the relocation records.
//!
//! N32 and N64 have explicit addends in object files and implicit
//! addends in dynamic relocations. N32 uses 64-bit registers but 32-bit
//! pointers, so it shares the ELF32 record layouts with O32.

use std::borrow::Borrow;

use mold_common::bits::sign_extend;
use mold_common::{error, fatal};

use crate::arch::{ElfClass, ElfTypes, Family, Target};
use crate::chunks::mips_got::GotKey;
use crate::chunks::{eh_frame, mips_abiflags, mips_got, mips_la25, mips_reginfo};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::{ObjectFile, cie_encodings, cie_ptr_size};
use crate::input_sections::{
    CieRecord, InputSection, NonAllocReloc, check_tlsle, scan_absrel, scan_pcrel,
};
use crate::symbol::{NEEDS_LA25, NEEDS_PLT, Symbol};

#[derive(Clone, Copy, Debug, Default)]
pub struct MipsTarget<A, const LE: bool>(A);

pub type Mips = MipsTarget<O32, false>;
pub type Mipsel = MipsTarget<O32, true>;
pub type MipsN32 = MipsTarget<N32, false>;
pub type MipsN32el = MipsTarget<N32, true>;
pub type Mips64 = MipsTarget<N64, false>;
pub type Mips64el = MipsTarget<N64, true>;

pub trait MipsAbi: Copy + Default + std::fmt::Debug + Send + Sync + 'static {
    const NAME_BE: &'static str;
    const NAME_LE: &'static str;
    const FLAGS: u32;
    type Class: ElfTypes;
    type Rel<E: Target>: RelRecord;
    type DynRel<E: Target>: RelRecord;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct O32;

impl MipsAbi for O32 {
    const NAME_BE: &'static str = "mips";
    const NAME_LE: &'static str = "mipsel";
    const FLAGS: u32 = EF_MIPS_ABI_O32;
    type Class = ElfClass<false>;
    type Rel<E: Target> = ElfRelNoAddend<E>;
    type DynRel<E: Target> = ElfRelNoAddend<E>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct N32;

impl MipsAbi for N32 {
    const NAME_BE: &'static str = "mipsn32";
    const NAME_LE: &'static str = "mipsn32el";
    const FLAGS: u32 = EF_MIPS_ABI2;
    type Class = ElfClass<false>;
    type Rel<E: Target> = ElfRela<E>;
    type DynRel<E: Target> = ElfRelNoAddend<E>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct N64;

impl MipsAbi for N64 {
    const NAME_BE: &'static str = "mips64";
    const NAME_LE: &'static str = "mips64el";
    const FLAGS: u32 = 0;
    type Class = ElfClass<true>;
    type Rel<E: Target> = Elf64MipsRela<E>;
    type DynRel<E: Target> = Elf64MipsRel<E>;
}

// N64 can compose up to three operations in a single relocation.
// RelRecord::r_type puts the first operation in the low byte on both
// big- and little-endian targets. We handle each supported combination
// as a single relocation type.
//
// For example, %hi(%neg(%gp_rel(foo))) computes the offset of foo from
// $gp, negates it and takes the high half. The prologue of foo combines
// it with the low half and adds $25 (the address of foo) to obtain $gp.
// In R_GP_64 and R_PC_64 the second operation selects a 64-bit result.
const R_GP_HI: u32 = R_MIPS_GPREL16 | (R_MIPS_SUB << 8) | (R_MIPS_HI16 << 16);
const R_GP_LO: u32 = R_MIPS_GPREL16 | (R_MIPS_SUB << 8) | (R_MIPS_LO16 << 16);
const R_GP_64: u32 = R_MIPS_GPREL32 | (R_MIPS_64 << 8);
const R_PC_64: u32 = R_MIPS_PC32 | (R_MIPS_64 << 8);
const R_NEG_32: u32 = R_MIPS_32 | (R_MIPS_SUB << 8) | (R_MIPS_32 << 16);
const R_ABS_64: u32 = R_MIPS_32 | (R_MIPS_64 << 8);

impl<A: MipsAbi, const LE: bool> MipsTarget<A, LE> {
    // N32 represents a compound relocation by consecutive ELF32 records
    // at the same offset. Read them as one operation using N64's encoding.
    // Leave the input intact for -r and --emit-relocs. Keep the index
    // of the first record so O32 can look ahead for a matching LO16.
    fn relocations<R: Borrow<ElfRel<Self>>>(
        rels: impl Iterator<Item = R>,
    ) -> impl Iterator<Item = (usize, R, u32)> {
        let mut rels = rels.enumerate().peekable();
        std::iter::from_fn(move || {
            let (i, first) = rels.next()?;
            let rel = first.borrow();
            let mut ty = rel.r_type();
            if A::FLAGS == EF_MIPS_ABI2 && ty != R_NONE {
                let mut shift = 8;
                while let Some((_, next)) = rels.peek() {
                    let next = next.borrow();
                    if next.r_offset() != rel.r_offset() || next.r_type() == R_NONE {
                        break;
                    }
                    if shift == 24 || next.r_sym() != 0 {
                        fatal!(
                            "unsupported compound MIPS relocation at offset {:#x}",
                            rel.r_offset()
                        );
                    }
                    ty |= next.r_type() << shift;
                    shift += 8;
                    rels.next();
                }
            }
            Some((i, first, ty))
        })
    }
}

/// The binding in the input file determines the meaning of GOT16.
/// A dummy symbol for a mergeable section replaces a local section symbol.
#[inline]
fn is_local<E: Target>(file: &ObjectFile<E>, rel: &ElfRel<E>) -> bool {
    let i = rel.r_sym() as usize;
    i < file.base.first_global || file.base.elf_syms.len() <= i
}

// The format of an implicit addend. In particular, GOT_HI16 and
// GOT_LO16 both store the entire 16-bit offset of the referenced symbol.
// It is the displacement of the GOT entry that gets split at link time.
enum AddendField {
    None,
    Word32,
    Word64,
    Hi16,
    Unsigned16,
    Signed(u32, u32), // width and shift
}

fn addend_field(ty: u32) -> AddendField {
    match ty {
        R_MIPS_32 | R_MIPS_REL32 | R_MIPS_GPREL32 | R_MIPS_PC32 | R_MIPS_EH
        | R_MIPS_TLS_DTPMOD32 | R_MIPS_TLS_DTPREL32 | R_MIPS_TLS_TPREL32 => AddendField::Word32,
        R_MIPS_64 | R_MIPS_TLS_DTPMOD64 | R_MIPS_TLS_DTPREL64 | R_MIPS_TLS_TPREL64 => {
            AddendField::Word64
        }
        R_MIPS_HI16
        | R_MIPS_GOT16
        | R_MIPS_PCHI16
        | R_MIPS_TLS_DTPREL_HI16
        | R_MIPS_TLS_TPREL_HI16 => AddendField::Hi16,
        R_MIPS_CALL16 | R_MIPS_GOT_DISP | R_MIPS_GOT_PAGE | R_MIPS_GOT_OFST | R_MIPS_GOT_HI16
        | R_MIPS_GOT_LO16 | R_MIPS_CALL_HI16 | R_MIPS_CALL_LO16 => AddendField::Unsigned16,
        R_MIPS_26 | R_MIPS_PC26_S2 => AddendField::Signed(26, 2),
        R_MIPS_PC21_S2 => AddendField::Signed(21, 2),
        R_MIPS_PC19_S2 => AddendField::Signed(19, 2),
        R_MIPS_PC18_S3 => AddendField::Signed(18, 3),
        R_MIPS_PC16 | R_MIPS_GNU_REL16_S2 => AddendField::Signed(16, 2),
        R_MIPS_16
        | R_MIPS_LO16
        | R_MIPS_PCLO16
        | R_MIPS_GPREL16
        | R_MIPS_LITERAL
        | R_MIPS_TLS_GD
        | R_MIPS_TLS_LDM
        | R_MIPS_TLS_GOTTPREL
        | R_MIPS_TLS_DTPREL_LO16
        | R_MIPS_TLS_TPREL_LO16 => AddendField::Signed(16, 0),
        _ => AddendField::None,
    }
}

/// Like InputSection::rel_addend, but also read the matching low half
/// when an O32 addend is split across two instructions.
///
/// The low immediate is signed. For example, the assembler encodes an
/// addend of 0x18000 as a high half of 2 and a low half of -0x8000.
/// Adding the symbol value can carry into the high half, so we need
/// the full addend even when applying just HI16.
fn input_addend<E: Target>(ctx: &Context<E>, isec: &InputSection<E>, rels: &[ElfRel<E>]) -> i64 {
    let rel = &rels[0];
    let a = isec.rel_addend(rel);
    if E::IS_RELA {
        return a;
    }

    // A jump to a section uses an unsigned offset within that section.
    let file = &ctx.objs[isec.file.index()];
    if rel.r_type() == R_MIPS_26
        && ctx.symbols[file.base.symbols[rel.r_sym() as usize]].st_type() == STT_SECTION
    {
        return a & 0x0fff_ffff;
    }

    let low_type = match rel.r_type() {
        R_MIPS_HI16 => R_MIPS_LO16,
        R_MIPS_GOT16 if is_local(file, rel) => R_MIPS_LO16,
        // get_addend treats GOT16 as a high half. For a global symbol
        // the same field holds the entire unsigned addend.
        R_MIPS_GOT16 => return (a >> 16) as u16 as i64,
        R_MIPS_PCHI16 => R_MIPS_PCLO16,
        R_MIPS_TLS_DTPREL_HI16 => R_MIPS_TLS_DTPREL_LO16,
        R_MIPS_TLS_TPREL_HI16 => R_MIPS_TLS_TPREL_LO16,
        _ => return a,
    };

    // The assembler puts the matching LO16 after HI16 in the relocation
    // table. Several HI16s may share the same LO16. Searching forward
    // from each high half handles both cases without a pairing table.
    for lo in &rels[1..] {
        if lo.r_type() == low_type && lo.r_sym() == rel.r_sym() {
            let mut b = isec.rel_addend(lo);
            if low_type == R_MIPS_PCLO16 {
                // Recover the low bits relative to the PC of the high half.
                b = (b + rel.r_offset() as i64 - lo.r_offset() as i64) as i16 as i64;
            }
            return (a + b) as i32 as i64;
        }
    }

    // GCC can leave an unpaired high half after dead code elimination.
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
    let a = input_addend(ctx, isec, rels);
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
pub(crate) fn is_dynamic(sym: &Symbol) -> bool {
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
    let addend = || input_addend(ctx, isec, rels);
    Some(match rel.r_type() {
        // A local GOT16 is paired with LO16. The input binding determines
        // whether the assembler emitted this pair, even for a global
        // symbol that the linker subsequently makes local.
        R_MIPS_GOT16 if is_local(file, rel) => (GotKey::PageRef(id(), addend()), true),
        // For a preemptible symbol we cannot round its address at link
        // time. Load its full address and leave the addend for GOT_OFST.
        R_MIPS_GOT_PAGE if is_dynamic(&ctx.symbols[id()]) => (GotKey::Addr(id(), 0), true),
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

// Replace a field at the low end of a 32-bit instruction. The existing
// bits may encode an implicit addend in O32.
fn write_field<E: Target>(loc: &mut [u8], val: u64, bits: u32) {
    let mask = (1u32 << bits) - 1;
    E::write_u32(loc, (E::read_u32(loc) & !mask) | (val as u32 & mask));
}

fn hi(val: u64) -> u64 {
    // The instruction adding the low half sign-extends its immediate.
    val.wrapping_add(0x8000) >> 16
}

// Redirect calls to the function's entry point only. PC-relative
// branches are relative to PC+4, so their addend includes a bias.
fn calls_entry(ty: u32, addend: i64) -> bool {
    addend == if ty == R_MIPS_26 { 0 } else { -4 }
}

// A partial link can mix PIC and non-PIC code. In that case only
// the symbol's STO_MIPS_PIC flag identifies a PIC definition.
pub(crate) fn is_pic<E: Target>(ctx: &Context<E>, sym: &Symbol) -> bool {
    sym.input_section().is_some_and(|isec| {
        ctx.objs[isec.file().index()].base.e_flags & EF_MIPS_PIC != 0 || sym.esym(ctx).mips_pic()
    })
}

/// Return the GOT entry for a CIE's reference to an imported personality
/// routine. Old compilers refer to it directly in non-PIC code. A PLT
/// entry would do, but dynamic loaders before glibc 2.9 don't support
/// R_MIPS_JUMP_SLOT. Like GNU ld, make the unwinder load the address from
/// the GOT.
pub(crate) fn personality_got_key<E: Target>(
    ctx: &Context<E>,
    file: &ObjectFile<E>,
    rel: &ElfRel<E>,
) -> Option<GotKey> {
    let id = file.base.symbols[rel.r_sym() as usize];
    is_dynamic(&ctx.symbols[id]).then_some(GotKey::Addr(id, 0))
}

// MIPS assemblers use absolute pointers even in position-independent
// .eh_frame. Keep the width of each pointer and make it PC-relative, so
// the loader needn't relocate the read-only unwind tables. The actual
// pointers are written by apply_eh_reloc.
pub(crate) fn rewrite_cie<E: Target>(
    ctx: &Context<E>,
    file: &ObjectFile<E>,
    cie: &CieRecord,
    dst: &mut [u8],
) {
    let isec = file.section_at(cie.section);
    let indirect = cie.rels(file).iter().any(|r| personality_got_key(ctx, file, r).is_some());
    if !ctx.args.pic && !indirect {
        return;
    }
    let mut has_fde_encoding = false;
    for (c, i) in cie_encodings(file, isec, cie.contents::<E>()) {
        has_fde_encoding |= c == b'R';
        if c == b'P' && indirect {
            dst[i] |= 0x80; // DW_EH_PE_indirect
        }
        if !ctx.args.pic {
            continue;
        }
        let enc = dst[i];
        if enc & 0x70 == 0 {
            let size = cie_ptr_size(file, isec, enc);
            let fmt = if size == 4 { DW_EH_PE_sdata4 } else { DW_EH_PE_sdata8 };
            // Preserve the indirect bit of a personality pointer.
            dst[i] = (enc & 0x80) | (DW_EH_PE_pcrel | fmt) as u8;
        }
    }
    if ctx.args.pic && !has_fde_encoding {
        fatal!("{}: no FDE pointer encoding for position-independent output", isec.display(file));
    }
}

// Keep the types in --emit-relocs consistent with the pointers
// we actually write. A partial link keeps the original encodings.
pub(crate) fn eh_reloc_type<E: Target>(ctx: &Context<E>, ty: u32) -> u32 {
    if !ctx.args.pic || ctx.args.relocatable {
        return ty;
    }
    match ty {
        R_MIPS_32 => R_MIPS_PC32,
        R_MIPS_64 => R_PC_64,
        _ => ty,
    }
}

impl<A: MipsAbi, const LE: bool> Target for MipsTarget<A, LE> {
    const IS_LITTLE: bool = LE;
    type Word = <A::Class as ElfTypes>::Word<Self>;
    type Sym = <A::Class as ElfTypes>::Sym<Self>;
    type Phdr = <A::Class as ElfTypes>::Phdr<Self>;
    type Chdr = <A::Class as ElfTypes>::Chdr<Self>;
    type Rel = A::Rel<Self>;
    type DynRel = A::DynRel<Self>;

    type InputSectionExtra = ();

    const NAME: &'static str = if LE { A::NAME_LE } else { A::NAME_BE };
    const FAMILY: Family = Family::Mips;
    const PAGE_SIZE: u64 = 65536;
    const E_MACHINE: u32 = EM_MIPS;
    const PLTGOT_SIZE: u64 = 0;
    // break
    const TRAP: &'static [u8] = if LE { &[13, 0, 0, 0] } else { &[0, 0, 0, 13] };

    const R_COPY: u32 = R_MIPS_COPY;
    const R_GLOB_DAT: u32 = R_MIPS_GLOB_DAT;
    const R_JUMP_SLOT: u32 = R_MIPS_JUMP_SLOT;
    const R_ABS: u32 = if Self::IS_64 { R_MIPS_64 } else { R_MIPS_32 };
    // We use REL32 with symbol index zero to add the load bias and
    // with a global symbol index to add the resolved symbol address.
    // In both cases the loader reads the addend from the relocated word.
    const R_RELATIVE: u32 =
        if Self::IS_64 { R_MIPS_REL32 | (R_MIPS_64 << 8) } else { R_MIPS_REL32 };
    const R_DYN_ABS: u32 = Self::R_RELATIVE;
    const R_DTPOFF: u32 = if Self::IS_64 { R_MIPS_TLS_DTPREL64 } else { R_MIPS_TLS_DTPREL32 };
    const R_TPOFF: u32 = if Self::IS_64 { R_MIPS_TLS_TPREL64 } else { R_MIPS_TLS_TPREL32 };
    const R_DTPMOD: u32 = if Self::IS_64 { R_MIPS_TLS_DTPMOD64 } else { R_MIPS_TLS_DTPMOD32 };
    const R_FUNCALL: &'static [u32] = &[
        R_MIPS_26,
        R_MIPS_PC16,
        R_MIPS_PC21_S2,
        R_MIPS_PC26_S2,
        R_MIPS_JALR,
        R_MIPS_CALL16,
        R_MIPS_CALL_HI16,
        R_MIPS_CALL_LO16,
    ];

    fn rel_to_string(ty: u32) -> std::borrow::Cow<'static, str> {
        if ty < 256 {
            return mips_rel_to_string(ty);
        }
        let [t, t2, t3, ssym] = ty.to_le_bytes();
        let name = |t| mips_rel_to_string(u32::from(t));
        let mut out = format!("{}/{}/{}", name(t), name(t2), name(t3));
        if ssym != 0 {
            out.push_str(&format!(" (ssym={ssym})"));
        }
        out.into()
    }

    fn eflags(ctx: &Context<Self>) -> u32 {
        mips_abiflags::eflags(ctx, A::FLAGS)
    }

    // PLT entries are used for direct calls from position-dependent code.
    // With immediate binding we can jump straight through the .got.plt slot.
    fn plt_entry_offset(_ctx: &Context<Self>, idx: u32) -> u64 {
        u64::from(idx) * mips_la25::entry_size::<Self>()
    }

    fn write_plt_header(_ctx: &Context<Self>, _buf: &mut [u8]) {}

    fn write_plt_entry(ctx: &Context<Self>, buf: &mut [u8], sym: &Symbol) {
        if ctx.args.pic {
            fatal!("MIPS: cannot create a PLT entry for {sym} in position-independent output");
        }
        mips_la25::write_stub::<Self>(buf, sym.gotplt_addr(ctx), true);
    }

    fn write_pltgot_entry(_ctx: &Context<Self>, _buf: &mut [u8], _sym: &Symbol) {
        unreachable!("MIPS has no .plt.got")
    }

    fn apply_eh_reloc(
        ctx: &Context<Self>,
        isec: &InputSection<Self>,
        rel: &ElfRel<Self>,
        loc: &mut [u8],
        p: u64,
        val: u64,
    ) {
        match eh_reloc_type(ctx, rel.r_type()) {
            R_NONE => {}
            R_MIPS_32 => Self::write_u32(loc, val as u32),
            R_MIPS_64 => Self::write_u64(loc, val),
            R_MIPS_PC32 => {
                let delta = val.wrapping_sub(p);
                if Self::IS_64 {
                    eh_frame::check_range(ctx, isec, rel, delta as i64, -(1 << 31), 1 << 31);
                }
                Self::write_u32(loc, delta as u32);
            }
            R_PC_64 => Self::write_u64(loc, val.wrapping_sub(p)),
            _ => eh_frame::unsupported::<Self>(rel),
        }
    }

    fn abs_relocations(rels: &[ElfRel<Self>]) -> impl Iterator<Item = &ElfRel<Self>> {
        Self::relocations(rels.iter()).filter_map(|(_, rel, ty)| (ty == Self::R_ABS).then_some(rel))
    }

    // Decide which references require a PLT entry, a copy relocation
    // or an LA25 stub. These decisions can turn a reference to an
    // imported symbol into a local GOT entry. The GOT allocator scans
    // the references by input file once those decisions are final.
    fn scan_relocations(ctx: &Context<Self>, isec: &InputSection<Self>) {
        let file = &ctx.objs[isec.file.index()];
        let rels = isec.rels(file);
        for (i, rel, ty) in Self::relocations(rels.iter()) {
            if ty == R_NONE || isec.record_undef_error_with_file(ctx, file, rel) {
                continue;
            }
            let id = file.base.symbols[rel.r_sym() as usize];
            let sym = &ctx.symbols[id];
            if sym.ty() == STT_GNU_IFUNC {
                error!("{sym}: GNU ifunc symbol is not supported on MIPS");
            }

            match ty {
                // Word-size absolute relocations are handled by the
                // output section. The other widths must be resolved now.
                _ if ty == Self::R_ABS => {}
                R_MIPS_HI16 | R_MIPS_LO16 if Some(id) == ctx.syms.gp_disp => {}
                // A local LO16 may be paired with GOT16 in PIC code.
                R_MIPS_LO16 if is_local(file, rel) => {}
                R_MIPS_16 | R_MIPS_32 | R_MIPS_64 | R_NEG_32 | R_ABS_64 | R_MIPS_HI16
                | R_MIPS_LO16 | R_MIPS_HIGHER | R_MIPS_HIGHEST => scan_absrel(ctx, isec, sym, rel),
                R_MIPS_26 | R_MIPS_PC16 | R_MIPS_GNU_REL16_S2 | R_MIPS_PC21_S2 | R_MIPS_PC26_S2 => {
                    if ctx.args.pic && (ty == R_MIPS_26 || sym.is_imported()) {
                        error!(
                            "{}: relocation {} against {sym} cannot be used in position-independent output",
                            isec.display(file),
                            rel.type_name::<Self>()
                        );
                    } else if sym.is_imported() {
                        sym.add_flags(NEEDS_PLT);
                    } else if !ctx.args.pic
                        && file.base.e_flags & EF_MIPS_PIC == 0
                        && calls_entry(ty, input_addend(ctx, isec, &rels[i..]))
                        && is_pic(ctx, sym)
                    {
                        sym.add_flags(NEEDS_LA25);
                    }
                }
                R_MIPS_PC32 | R_PC_64 | R_MIPS_PC18_S3 | R_MIPS_PC19_S2 | R_MIPS_PCHI16
                | R_MIPS_PCLO16 | R_MIPS_GPREL16 | R_MIPS_GPREL32 | R_GP_64 | R_MIPS_LITERAL => {
                    scan_pcrel(ctx, isec, sym, rel)
                }
                R_MIPS_TLS_TPREL_HI16
                | R_MIPS_TLS_TPREL_LO16
                | R_MIPS_TLS_TPREL32
                | R_MIPS_TLS_TPREL64 => check_tlsle(ctx, isec, sym, rel),
                R_MIPS_TLS_GD | R_MIPS_TLS_LDM | R_MIPS_TLS_GOTTPREL => {
                    if isec.rel_addend(rel) != 0 {
                        error!(
                            "{}: nonzero addend for {} against {sym}",
                            isec.display(file),
                            rel.type_name::<Self>()
                        );
                    }
                }
                R_MIPS_GOT16
                | R_MIPS_GOT_DISP
                | R_MIPS_CALL16
                | R_MIPS_GOT_PAGE
                | R_MIPS_GOT_OFST
                | R_MIPS_GOT_HI16
                | R_MIPS_GOT_LO16
                | R_MIPS_CALL_HI16
                | R_MIPS_CALL_LO16
                | R_MIPS_TLS_DTPREL_HI16
                | R_MIPS_TLS_DTPREL_LO16
                | R_MIPS_TLS_DTPREL32
                | R_MIPS_TLS_DTPREL64
                | R_GP_HI
                | R_GP_LO
                | R_MIPS_JALR => {}
                _ => error!(
                    "{}: unknown relocation: {}",
                    isec.display(file),
                    Self::rel_to_string(ty)
                ),
            }
        }
    }

    fn apply_reloc_alloc(
        ctx: &Context<Self>,
        isec: &InputSection<Self>,
        rels: &mut [ElfRel<Self>],
        buf: &mut [u8],
    ) {
        let file = &ctx.objs[isec.file.index()];
        let addr = isec.addr(ctx);
        let got = ctx.mips_got.as_ref().unwrap().for_section(ctx, isec);
        let gp = got.gp(ctx);

        for (i, rel, ty) in Self::relocations(rels.iter()) {
            // JALR is a hint that an indirect call could be relaxed
            // to a direct branch. We leave the original call in place.
            if matches!(ty, R_NONE | R_MIPS_JALR) || ty == Self::R_ABS {
                continue;
            }
            let id = file.base.symbols[rel.r_sym() as usize];
            let sym = &ctx.symbols[id];
            let loc = &mut buf[rel.r_offset() as usize..];
            let check = |val: i64, bits: u32| {
                let limit = 1i64 << (bits - 1);
                isec.check_range(ctx, rel, val, -limit, limit);
            };
            // On N64, LUI sign-extends the high half too. The signed
            // low half shifts the representable interval down by 0x8000.
            let check_pair = |val: i64| {
                if Self::IS_64 {
                    isec.check_range(ctx, rel, val, -0x8000_8000, 0x7fff_8000);
                }
            };

            if let Some((key, short)) = got_key(ctx, isec, &rels[i..]) {
                let disp = got.disp(ctx, key);
                if short {
                    check(disp, 16);
                } else {
                    check_pair(disp);
                }
                let val = if matches!(ty, R_MIPS_GOT_HI16 | R_MIPS_CALL_HI16) {
                    hi(disp as u64)
                } else {
                    disp as u64
                };
                write_field::<Self>(loc, val, 16);
                continue;
            }

            let a = input_addend(ctx, isec, &rels[i..]);
            let p = addr + rel.r_offset();
            let sa = sym.addr(ctx).wrapping_add_signed(a);
            let gprel = || {
                let mut val = sa.wrapping_sub(gp);
                if is_local(file, rel) {
                    val = val.wrapping_add(mips_reginfo::gp0(ctx, isec.file));
                }
                val
            };
            let branch_target = || {
                // A PIC caller of the same symbol already supplies $25.
                if !ctx.args.pic
                    && file.base.e_flags & EF_MIPS_PIC == 0
                    && calls_entry(ty, a)
                    && sym.has_la25(&ctx.symbols)
                {
                    return sym.la25_addr(ctx).wrapping_add_signed(a);
                }
                sa
            };
            let check_alignment = |val: u64, shift: u32| {
                if val & ((1 << shift) - 1) != 0 {
                    error!(
                        "{}: unaligned target for {} against {sym}",
                        isec.display(file),
                        rel.type_name::<Self>()
                    );
                }
            };

            let imm = match ty {
                R_MIPS_16 => {
                    check(sa as i64, 16);
                    sa
                }
                R_MIPS_32 => {
                    isec.check_range(ctx, rel, sa as i64, -(1 << 31), 1 << 32);
                    Self::write_u32(loc, sa as u32);
                    continue;
                }
                R_NEG_32 => {
                    Self::write_u32(loc, sa.wrapping_neg() as u32);
                    continue;
                }
                R_MIPS_64 | R_ABS_64 => {
                    Self::write_u64(loc, sa);
                    continue;
                }
                R_MIPS_HI16 | R_MIPS_LO16 => {
                    // O32's .cpload uses a pair of instructions at P and
                    // P+4 to compute the distance from the first to $gp.
                    let val = if Some(id) == ctx.syms.gp_disp {
                        let bias = if ty == R_MIPS_LO16 { 4 } else { 0 };
                        gp.wrapping_sub(p).wrapping_add_signed(a).wrapping_add(bias)
                    } else if Some(id) == ctx.syms.gnu_local_gp {
                        gp.wrapping_add_signed(a)
                    } else {
                        sa
                    };
                    if ty == R_MIPS_HI16 { hi(val) } else { val }
                }
                // A 64-bit address can be built from four 16-bit pieces.
                // Each lower piece is added as a signed immediate, so
                // account for a possible carry from each of them.
                R_MIPS_HIGHER => sa.wrapping_add(0x8000_8000) >> 32,
                R_MIPS_HIGHEST => sa.wrapping_add(0x8000_8000_8000) >> 48,
                R_GP_HI | R_GP_LO => {
                    let val = gprel().wrapping_neg();
                    check_pair(val as i64);
                    if ty == R_GP_HI { hi(val) } else { val }
                }
                R_MIPS_GPREL16 | R_MIPS_LITERAL => {
                    let val = gprel();
                    check(val as i64, 16);
                    val
                }
                R_MIPS_GPREL32 => {
                    let val = gprel();
                    if Self::IS_64 {
                        check(val as i64, 32);
                    }
                    Self::write_u32(loc, val as u32);
                    continue;
                }
                R_GP_64 => {
                    Self::write_u64(loc, gprel());
                    continue;
                }
                // GOT_OFST supplies the low 16 bits of the address.
                // For a preemptible symbol, got_key arranged for the
                // GOT load to supply the full symbol address already.
                R_MIPS_GOT_OFST if is_dynamic(sym) => {
                    check(a, 16);
                    a as u64
                }
                R_MIPS_GOT_OFST => sa,
                R_MIPS_26 => {
                    let target = branch_target();
                    // J and JAL replace the low 28 bits of PC+4. Even
                    // adjacent instructions can straddle this boundary.
                    let mask = if Self::IS_64 { u64::MAX } else { u32::MAX as u64 };
                    if ((target ^ p.wrapping_add(4)) & mask) >> 28 != 0 {
                        error!(
                            "{}: relocation R_MIPS_26 against {sym} out of range: {target:#x} is outside the 256 MiB region of PC+4 ({:#x})",
                            isec.display(file),
                            p.wrapping_add(4)
                        );
                    }
                    check_alignment(target, 2);
                    write_field::<Self>(loc, target >> 2, 26);
                    continue;
                }
                R_MIPS_PC16 | R_MIPS_GNU_REL16_S2 | R_MIPS_PC21_S2 | R_MIPS_PC26_S2
                | R_MIPS_PC18_S3 | R_MIPS_PC19_S2 => {
                    let (value, width, shift) = match ty {
                        R_MIPS_PC18_S3 => (sa.wrapping_sub(p & !7), 18, 3),
                        R_MIPS_PC19_S2 => (sa.wrapping_sub(p), 19, 2),
                        R_MIPS_PC21_S2 => (branch_target().wrapping_sub(p), 21, 2),
                        R_MIPS_PC26_S2 => (branch_target().wrapping_sub(p), 26, 2),
                        _ => (branch_target().wrapping_sub(p), 16, 2),
                    };
                    check_alignment(value, shift);
                    check(value as i64, width + shift);
                    write_field::<Self>(loc, value >> shift, width);
                    continue;
                }
                R_MIPS_PCHI16 => hi(sa.wrapping_sub(p)),
                R_MIPS_PCLO16 => sa.wrapping_sub(p),
                R_MIPS_PC32 => {
                    let val = sa.wrapping_sub(p);
                    if Self::IS_64 {
                        check(val as i64, 32);
                    }
                    Self::write_u32(loc, val as u32);
                    continue;
                }
                R_PC_64 => {
                    Self::write_u64(loc, sa.wrapping_sub(p));
                    continue;
                }
                R_MIPS_TLS_TPREL_HI16 => hi(sa.wrapping_sub(ctx.tp_addr)),
                R_MIPS_TLS_TPREL_LO16 => sa.wrapping_sub(ctx.tp_addr),
                R_MIPS_TLS_DTPREL_HI16 => hi(sa.wrapping_sub(ctx.dtp_addr)),
                R_MIPS_TLS_DTPREL_LO16 => sa.wrapping_sub(ctx.dtp_addr),
                R_MIPS_TLS_DTPREL32 | R_MIPS_TLS_TPREL32 => {
                    let base = if ty == R_MIPS_TLS_TPREL32 { ctx.tp_addr } else { ctx.dtp_addr };
                    Self::write_u32(loc, sa.wrapping_sub(base) as u32);
                    continue;
                }
                R_MIPS_TLS_DTPREL64 | R_MIPS_TLS_TPREL64 => {
                    let base = if ty == R_MIPS_TLS_TPREL64 { ctx.tp_addr } else { ctx.dtp_addr };
                    Self::write_u64(loc, sa.wrapping_sub(base));
                    continue;
                }
                _ => unreachable!("unexpected relocation {}", rel.type_name::<Self>()),
            };
            write_field::<Self>(loc, imm, 16);
        }
    }

    fn apply_reloc_nonalloc(ctx: &Context<Self>, isec: &InputSection<Self>, buf: &mut [u8]) {
        let file = &ctx.objs[isec.file.index()];
        let mut cache = crate::input_sections::FragmentLookup::default();
        for (_, rel, ty) in Self::relocations(isec.relocations(ctx)) {
            let Some(NonAllocReloc { sym, s, a, frag }) =
                isec.resolve_nonalloc(ctx, file, &rel, &mut cache)
            else {
                continue;
            };
            let val = s.wrapping_add(a);
            let tombstone = isec.tombstone(ctx, sym, frag);
            let loc = &mut buf[rel.r_offset() as usize..];
            match ty {
                R_MIPS_32 => Self::write_u32(loc, tombstone.unwrap_or(val) as u32),
                R_NEG_32 => Self::write_u32(loc, tombstone.unwrap_or(val.wrapping_neg()) as u32),
                R_MIPS_64 | R_ABS_64 => Self::write_u64(loc, tombstone.unwrap_or(val)),
                R_MIPS_TLS_DTPREL32 => {
                    Self::write_u32(loc, tombstone.unwrap_or(val.wrapping_sub(ctx.dtp_addr)) as u32)
                }
                R_MIPS_TLS_DTPREL64 => {
                    Self::write_u64(loc, tombstone.unwrap_or(val.wrapping_sub(ctx.dtp_addr)))
                }
                _ => fatal!(
                    "{}: invalid relocation for non-allocated sections: {}",
                    isec.display(file),
                    Self::rel_to_string(ty)
                ),
            }
        }
    }

    // Read a single field. input_addend combines the two halves of a
    // split addend when the rest of the relocation table is available.
    // For split references to mergeable strings and constants, we rely
    // on the assembler keeping the local symbol so merging doesn't need
    // to reconstruct the offset from the two halves.
    fn get_addend(loc: &[u8], rel: &ElfRel<Self>) -> i64 {
        if Self::IS_RELA {
            return rel.r_addend();
        }
        match addend_field(rel.r_type()) {
            AddendField::None => 0,
            AddendField::Word32 => Self::read_i32(loc) as i64,
            AddendField::Word64 => Self::read_i64(loc),
            AddendField::Hi16 => (Self::read_u32(loc) as i16 as i64) << 16,
            AddendField::Unsigned16 => Self::read_u32(loc) as u16 as i64,
            AddendField::Signed(bits, shift) => {
                sign_extend(Self::read_u32(loc) as u64, bits) << shift
            }
        }
    }

    // Write an updated implicit addend when combining objects with -r.
    fn write_addend(loc: &mut [u8], val: i64, rel: &ElfRel<Self>) {
        let (width, bits) = match addend_field(rel.r_type()) {
            AddendField::None => return,
            AddendField::Word32 => return Self::write_i32(loc, val as i32),
            AddendField::Word64 => return Self::write_i64(loc, val),
            AddendField::Hi16 => (16, (val + 0x8000) >> 16),
            AddendField::Unsigned16 => (16, val),
            AddendField::Signed(bits, shift) => (bits, val >> shift),
        };
        write_field::<Self>(loc, bits as u64, width);
    }
}
