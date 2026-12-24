//! The ARM64 (AArch64) target.

use std::path::Path;

use mold_common::bits::{bits, sign_extend};
use mold_common::bytes::display;
use mold_common::endian::{read_ul32, write_ul32, write_ul64};
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::{SplitRef, Target, has_reloc_form, reloc_form};
use crate::chunks::delay_init::{DelayCode, DelayTarget, DelayUse};
use crate::chunks::lazy_helpers::{LazyTarget, LazyUse};
use crate::chunks::{delay_init, lazy_helpers, objc_stubs, stub_helper, stubs};
use crate::context::Context;
use crate::dtrace::SiteKind;
use crate::input_files::{ObjectFile, section_target};
use crate::input_sections::{InputSection, Reloc, RelocTarget};
use crate::macho::*;
use crate::symbol::{NEEDS_GOT, NEEDS_STUB};

#[derive(Clone, Copy, Default)]
pub struct Arm64<const AUTH: bool>;

// The immediate fields relocations fill: B/BL's imm26, ADRP's
// immlo:immhi, and the imm12 of ADD, LDR and STR.
const B_IMM: u32 = 0x03ff_ffff;
const ADRP_IMM: u32 = 0x60ff_ffe0;
const IMM12: u32 = 0x003f_fc00;

fn page(val: u64) -> u64 {
    val & !0xfff
}

/// Computes the ADRP immediate for reaching `hi`'s page from `lo`'s page.
fn page_offset(hi: u64, lo: u64) -> u32 {
    let val = page(hi).wrapping_sub(page(lo));
    ((bits(val, 13, 12) << 29) | (bits(val, 32, 14) << 5)) as u32
}

/// Points the ADRP at `loc`, whose address is `lo`, at `hi`'s page. The
/// immediate the object left is replaced: under an ADDEND record,
/// ld-prime ignores it.
fn write_adrp(loc: &mut [u8], hi: u64, lo: u64) {
    write_ul32(loc, (read_ul32(loc) & !ADRP_IMM) | page_offset(hi, lo));
}

/// Whether an ADRP at `lo` reaches `hi`'s page: its signed 21-bit
/// immediate counts 4 KiB pages, from 4 GiB below up to 4 GiB above.
fn adrp_reaches(hi: u64, lo: u64) -> bool {
    let delta = page(hi).wrapping_sub(page(lo)) as i64;
    (-(1 << 32)..1 << 32).contains(&delta)
}

/// Checks that the ADRP of relocation `r` of subsection `isec`, at `p`,
/// reaches the page of `t`, its target or the GOT slot it loads.
fn check_adrp(ctx: &Context<impl Target>, isec: &InputSection, r: &Reloc, p: u64, t: u64) {
    if adrp_reaches(t, p) {
        return;
    }
    let name = r.target_name(ctx, &ctx.objs[isec.file as usize]);
    let name = display(&name);
    let msg = format_args!("ADRP out of range, from 0x{p:08X} to 0x{t:08X} ('{name}')");
    isec.fixup_error(ctx, r.offset, msg);
}

/// Whether an instruction is "ldr Xt|Wt, [Xn, #imm]".
fn is_ldr_imm(insn: u32) -> bool {
    insn & 0xbfc0_0000 == 0xb940_0000
}

/// Writes an immediate to an ADD, LDR or STR instruction. Fails with
/// the access size of an LDR or STR whose target it doesn't divide.
fn write_add_ldst(loc: &mut [u8], val: u64) -> Result<(), u32> {
    let insn = read_ul32(loc);
    let mut scale = 0;

    if insn & 0x3b00_0000 == 0x3900_0000 {
        // LDR/STR accesses an aligned 1, 2, 4, 8 or 16 byte data on memory.
        // The immediate is scaled by the data size, so we need to know the
        // data size to write a correct immediate.
        //
        // The most significant two bits of the instruction usually
        // specifies the data size.
        scale = bits(insn as u64, 31, 30);

        // Vector and byte LDR/STR shares the same scale bits.
        // We can distinguish them by looking at other bits.
        if scale == 0 && insn & 0x0480_0000 == 0x0480_0000 {
            scale = 4;
        }
    }

    // The scaled unsigned-offset encoding cannot represent a
    // misaligned target. Silently dropping the low bits would load a
    // neighboring slot.
    if scale > 0 && val & ((1u64 << scale) - 1) != 0 {
        return Err(1 << scale);
    }

    // Bits [21:10] hold the 12-bit immediate. Compilers usually leave
    // them zero, but OR-ing without clearing would mix a leftover
    // placeholder with the final page offset.
    let imm = (bits(val, 11, scale as u32) as u32) << 10;
    write_ul32(loc, (insn & !IMM12) | imm);
    Ok(())
}

/// Reports an LDR or STR, relocation `r` of subsection `isec`, whose
/// target (or the GOT slot it loads) its access size doesn't divide.
fn report_ldst_alignment(ctx: &Context<impl Target>, isec: &InputSection, r: &Reloc, size: u32) {
    let target = r.target_name(ctx, &ctx.objs[isec.file as usize]);
    let target = display(&target);
    let msg = format_args!(
        "target '{target}' not {size}-byte aligned, which is required by LDR/STR instruction"
    );
    isec.fixup_error(ctx, r.offset, msg);
}

// Linker optimization hints (LC_LINKER_OPTIMIZATION_HINT). A compiler
// can't know how far a symbol will land, so it materializes addresses
// with adrp and leaves hints naming the instructions of each sequence,
// for the linker to shorten once addresses are final. ld-prime ignores
// them, but ld64 applies them, and so do we, reading each target address
// back from the relocated instructions.

const NOP: u32 = 0xd503_201f;

/// What the bl or b of a DTrace probe site becomes, if relocation `r`
/// is one (see dtrace): a nop, or for an is-enabled test "movz x0, #0",
/// its result false.
fn dtrace_site_insn(ctx: &Context<impl Target>, file: &ObjectFile, r: &Reloc) -> Option<u32> {
    let id = r.sym(file)?;
    match crate::dtrace::site_kind(ctx, id)? {
        SiteKind::Probe => Some(NOP),
        SiteKind::IsEnabled => Some(0xd280_0000),
    }
}

/// Whether `to` is in reach of an adr or a literal load at `from`:
/// within 1 MiB either way.
fn within_1mb(from: u64, to: u64) -> bool {
    let delta = to.wrapping_sub(from) as i64;
    -(1 << 20) < delta && delta < 1 << 20
}

fn is_adrp(insn: u32) -> bool {
    insn & 0x9f00_0000 == 0x9000_0000
}

/// The page an adrp at `pc` puts in its register.
fn adrp_page(insn: u32, pc: u64) -> u64 {
    let imm = bits(insn as u64, 30, 29) | (bits(insn as u64, 23, 5) << 2);
    page(pc).wrapping_add_signed(sign_extend(imm, 21) << 12)
}

fn adr(rd: u32, target: u64, pc: u64) -> u32 {
    let delta = target.wrapping_sub(pc) as u32;
    0x1000_0000 | ((delta & 3) << 29) | ((delta & 0x1f_fffc) << 3) | rd
}

/// "add Xd, Xn, #imm".
struct Add {
    rd: u32,
    rn: u32,
    imm: u64,
}

fn parse_add(insn: u32) -> Option<Add> {
    (insn & 0xffc0_0000 == 0x9100_0000).then(|| Add {
        rd: insn & 0x1f,
        rn: (insn >> 5) & 0x1f,
        imm: bits(insn as u64, 21, 10),
    })
}

/// A load or store with a scaled unsigned offset, "ldr Rt, [Xn, #imm]"
/// or "str Rt, [Xn, #imm]", taken apart.
struct LoadStore {
    insn: u32,
    reg: u32,
    base: u32,
    /// In bytes: the 12-bit immediate times `size`.
    offset: u64,
    size: u64,
    is_store: bool,
    is_float: bool,
    is_ldrsw: bool,
}

fn parse_ldst(insn: u32) -> Option<LoadStore> {
    if insn & 0x3b00_0000 != 0x3900_0000 {
        return None;
    }
    // The size and opc fields. A vector register's 16-byte access
    // takes the encodings of the sign-extending byte loads.
    let is_float = insn & 0x0400_0000 != 0;
    let (size, is_store) = match insn & 0xc0c0_0000 {
        0x0000_0000 => (1, true),
        0x0040_0000 => (1, false),
        0x0080_0000 if is_float => (16, true),
        0x00c0_0000 if is_float => (16, false),
        0x0080_0000 | 0x00c0_0000 => (1, false),
        0x4000_0000 => (2, true),
        0x4040_0000 | 0x4080_0000 | 0x40c0_0000 => (2, false),
        0x8000_0000 => (4, true),
        0x8040_0000 | 0x8080_0000 => (4, false),
        0xc000_0000 => (8, true),
        0xc040_0000 => (8, false),
        _ => return None,
    };
    Some(LoadStore {
        insn,
        reg: insn & 0x1f,
        base: (insn >> 5) & 0x1f,
        offset: bits(insn as u64, 21, 10) * size,
        size,
        is_store,
        is_float,
        is_ldrsw: insn & 0xc0c0_0000 == 0x8080_0000,
    })
}

impl LoadStore {
    /// Whether the access has a pc-relative literal form: loads of 4, 8
    /// and 16 bytes do; smaller loads and stores don't.
    fn has_literal_form(&self) -> bool {
        self.size >= 4 && !self.is_store
    }

    /// This load as a literal load of `target`.
    fn to_literal(&self, target: u64, pc: u64) -> u32 {
        let op = match (self.size, self.is_float) {
            (4, true) => 0x1c00_0000,
            (4, false) if self.is_ldrsw => 0x9800_0000,
            (4, false) => 0x1800_0000,
            (8, true) => 0x5c00_0000,
            (8, false) => 0x5800_0000,
            _ => 0x9c00_0000,
        };
        let delta = target.wrapping_sub(pc) as u32;
        op | ((delta << 3) & 0x00ff_ffe0) | self.reg
    }

    /// This access through another base register and byte offset.
    fn with_base(&self, base: u32, offset: u64) -> u32 {
        (self.insn & 0xffc0_001f) | (base << 5) | (((offset / self.size) as u32) << 10)
    }
}

/// Whether a record's pcrel, p2size and extern fields are ones its type
/// takes. Only an UNSIGNED may be section-relative. An assembler writes
/// other forms for `.short sym` or `.quad sym@GOT`.
#[inline]
fn is_supported<const AUTH: bool>(r: &MachRel) -> bool {
    let forms = match r.ty() {
        ARM64_RELOC_UNSIGNED => {
            reloc_form(false, 2, true)
                | reloc_form(false, 3, true)
                | reloc_form(false, 2, false)
                | reloc_form(false, 3, false)
        }
        ARM64_RELOC_SUBTRACTOR => reloc_form(false, 2, true) | reloc_form(false, 3, true),
        ARM64_RELOC_BRANCH26
        | ARM64_RELOC_PAGE21
        | ARM64_RELOC_GOT_LOAD_PAGE21
        | ARM64_RELOC_TLVP_LOAD_PAGE21
        | ARM64_RELOC_POINTER_TO_GOT => reloc_form(true, 2, true),
        ARM64_RELOC_PAGEOFF12
        | ARM64_RELOC_GOT_LOAD_PAGEOFF12
        | ARM64_RELOC_TLVP_LOAD_PAGEOFF12 => reloc_form(false, 2, true),
        ARM64_RELOC_ADDEND => reloc_form(false, 2, false),
        ARM64_RELOC_AUTHENTICATED_POINTER if AUTH => reloc_form(false, 3, true),
        _ => 0,
    };
    has_reloc_form(r, forms)
}

/// Fails the link on record `i` of section `hdr` if it is one the
/// linker can't apply, `loc` being the bytes it applies to: one of a
/// form its type doesn't take, a 4-byte UNSIGNED but as the second half
/// of a SUBTRACTOR pair (`.long sym` makes one, a 32-bit pointer no
/// 64-bit image can hold), or the page offset of a GOT load on anything
/// but an add or an 8-byte load, or of a TLV load on anything but a
/// load. The assembler writes those for `ldr w0, [x0, sym@GOTPAGEOFF]`
/// or a store, and relaxing such a load to an add would compute
/// something else.
#[inline]
fn check_reloc<const AUTH: bool>(
    file: &Path,
    hdr: &MachSection,
    rels: &[MachRel],
    i: usize,
    loc: &[u8],
) {
    let r = &rels[i];
    let pointer32 = r.ty() == ARM64_RELOC_UNSIGNED
        && r.p2size() == 2
        && (i == 0 || rels[i - 1].ty() != ARM64_RELOC_SUBTRACTOR);
    if !is_supported::<AUTH>(r) || pointer32 {
        crate::arch::bad_reloc(file, hdr, r, "unsupported relocation");
    }
    let load = || parse_ldst(read_ul32(loc)).filter(|ls| !ls.is_store);
    let ok = match r.ty() {
        ARM64_RELOC_GOT_LOAD_PAGEOFF12 => {
            // "add Wd|Xd, Wn|Xn, #imm" with an unshifted immediate
            read_ul32(loc) & 0x7fc0_0000 == 0x1100_0000 || load().is_some_and(|ls| ls.size == 8)
        }
        ARM64_RELOC_TLVP_LOAD_PAGEOFF12 => load().is_some(),
        _ => true,
    };
    if !ok {
        crate::arch::bad_reloc(file, hdr, r, "relocation on an invalid instruction");
    }
}

/// Whether a relocation is the page half of a reference: of a GOT
/// slot's, or one relaxed from it, if `got`.
fn is_page_rel(rel: Option<&Reloc>, got: bool) -> bool {
    match rel.map(|r| r.ty) {
        Some(ARM64_RELOC_PAGE21) => !got,
        Some(ARM64_RELOC_GOT_LOAD_PAGE21 | ARM64_RELOC_TLVP_LOAD_PAGE21) => true,
        _ => false,
    }
}

fn is_pageoff_rel(rel: Option<&Reloc>, got: bool) -> bool {
    match rel.map(|r| r.ty) {
        Some(ARM64_RELOC_PAGEOFF12) => !got,
        Some(ARM64_RELOC_GOT_LOAD_PAGEOFF12 | ARM64_RELOC_TLVP_LOAD_PAGEOFF12) => true,
        _ => false,
    }
}

/// An instruction a hint names: its offset in its subsection, its
/// output address and the relocation the object put on it.
#[derive(Clone, Copy, Default)]
struct HintInsn<'a> {
    off: usize,
    addr: u64,
    rel: Option<&'a Reloc>,
}

/// A hint's instructions, in their subsection's output bytes.
struct Hint<'a> {
    obj: &'a ObjectFile,
    buf: &'a mut [u8],
    insns: [HintInsn<'a>; 3],
    n: usize,
}

impl Hint<'_> {
    fn get(&self, i: usize) -> u32 {
        read_ul32(&self.buf[self.insns[i].off..])
    }

    fn set(&mut self, i: usize, insn: u32) {
        write_ul32(&mut self.buf[self.insns[i].off..], insn);
    }

    fn addr(&self, i: usize) -> u64 {
        self.insns[i].addr
    }

    /// Whether the relocations are those of the sequence the hint
    /// describes: the first two instructions carry the page and
    /// page-offset halves of one reference, and a third carries none -
    /// its offset is the compiler's own.
    fn has_page_pair(&self, got: bool) -> bool {
        let (a, b) = (self.insns[0].rel, self.insns[1].rel);
        is_page_rel(a, got)
            && is_pageoff_rel(b, got)
            && a.zip(b).is_some_and(|(r, s)| {
                r.target() == s.target() && r.addend(self.obj) == s.addend(self.obj)
            })
            && (self.n < 3 || self.insns[2].rel.is_none())
    }
}

/// AdrpAdrp: two adrp of one page into one register; the second is
/// redundant. It runs after the other kinds, which may have rewritten
/// either adrp.
fn loh_adrp_adrp(h: &mut Hint) {
    let (a, b) = (h.get(0), h.get(1));
    if is_page_rel(h.insns[0].rel, false)
        && is_page_rel(h.insns[1].rel, false)
        && is_adrp(a)
        && is_adrp(b)
        && a & 0x1f == b & 0x1f
        && adrp_page(a, h.addr(0)) == adrp_page(b, h.addr(1))
    {
        h.set(1, NOP);
    }
}

/// AdrpLdr: a load from within 1 MiB of the ldr becomes a literal load.
fn loh_adrp_ldr(h: &mut Hint) {
    let a = h.get(0);
    let Some(ld) = parse_ldst(h.get(1)) else { return };
    if !h.has_page_pair(false) || !is_adrp(a) || ld.base != a & 0x1f {
        return;
    }
    let target = adrp_page(a, h.addr(0)) + ld.offset;
    if ld.has_literal_form() && target.is_multiple_of(4) && within_1mb(h.addr(1), target) {
        h.set(0, NOP);
        h.set(1, ld.to_literal(target, h.addr(1)));
    }
}

/// AdrpAdd: an address within 1 MiB of the adrp becomes an adr.
fn loh_adrp_add(h: &mut Hint) {
    let a = h.get(0);
    let Some(add) = parse_add(h.get(1)) else { return };
    if !h.has_page_pair(false) || !is_adrp(a) || add.rn != a & 0x1f {
        return;
    }
    let target = adrp_page(a, h.addr(0)) + add.imm;
    if within_1mb(h.addr(0), target) {
        h.set(0, adr(add.rd, target, h.addr(0)));
        h.set(1, NOP);
    }
}

/// The adrp+add of AdrpAddLdr and AdrpAddStr, with the access through
/// it: the address the pair computes, the add, and the access.
fn adrp_add_ldst(h: &Hint) -> Option<(u64, Add, LoadStore)> {
    let a = h.get(0);
    let add = parse_add(h.get(1))?;
    let ls = parse_ldst(h.get(2))?;
    (h.has_page_pair(false) && is_adrp(a) && add.rn == a & 0x1f && ls.base == add.rd)
        .then(|| (adrp_page(a, h.addr(0)) + add.imm, add, ls))
}

/// AdrpAddLdr: a load through adrp+add. From within 1 MiB of the
/// load, it becomes a literal load; within 1 MiB of the adrp, the
/// address an adr; else, if the load has no offset of its own, the add
/// folds into it.
fn loh_adrp_add_ldr(h: &mut Hint) {
    let Some((addr, add, ld)) = adrp_add_ldst(h) else { return };
    let target = addr + ld.offset;
    if ld.has_literal_form() && target.is_multiple_of(4) && within_1mb(h.addr(2), target) {
        h.set(0, NOP);
        h.set(1, NOP);
        h.set(2, ld.to_literal(target, h.addr(2)));
    } else if within_1mb(h.addr(0), target) {
        h.set(0, adr(ld.base, target, h.addr(0)));
        h.set(1, NOP);
        h.set(2, ld.with_base(ld.base, 0));
    } else if addr.is_multiple_of(ld.size) && ld.offset == 0 {
        h.set(1, NOP);
        h.set(2, ld.with_base(add.rn, add.imm));
    }
}

/// AdrpAddStr: a store through adrp+add, as AdrpAddLdr but for the
/// literal form stores lack.
fn loh_adrp_add_str(h: &mut Hint) {
    let Some((addr, add, st)) = adrp_add_ldst(h) else { return };
    if !st.is_store {
        return;
    }
    let target = addr + st.offset;
    if within_1mb(h.addr(0), target) {
        h.set(0, adr(st.base, target, h.addr(0)));
        h.set(1, NOP);
        h.set(2, st.with_base(st.base, 0));
    } else if addr.is_multiple_of(st.size) && st.offset == 0 {
        h.set(1, NOP);
        h.set(2, st.with_base(add.rn, add.imm));
    }
}

/// The GOT load of the AdrpLdrGot kinds as it now stands: a load of
/// the slot at the address given, or an add computing the target
/// itself if the load was relaxed.
enum GotLoad {
    Slot(u64, LoadStore),
    Relaxed(u64, Add),
}

fn got_load(h: &Hint) -> Option<GotLoad> {
    let a = h.get(0);
    if !h.has_page_pair(true) || !is_adrp(a) {
        return None;
    }
    let page = adrp_page(a, h.addr(0));
    let b = h.get(1);
    if let Some(ld) = parse_ldst(b) {
        let ok = ld.size == 8 && !ld.is_float && !ld.is_store && ld.base == a & 0x1f;
        return ok.then(|| GotLoad::Slot(page + ld.offset, ld));
    }
    let add = parse_add(b)?;
    (add.rn == a & 0x1f).then(|| GotLoad::Relaxed(page + add.imm, add))
}

/// AdrpLdrGot: a GOT load. A slot within 1 MiB of the load is loaded
/// by a literal load; relaxed, a target within 1 MiB of the adrp is
/// computed by an adr.
fn loh_adrp_ldr_got(h: &mut Hint) {
    match got_load(h) {
        Some(GotLoad::Slot(slot, got)) if within_1mb(h.addr(1), slot) => {
            h.set(0, NOP);
            h.set(1, got.to_literal(slot, h.addr(1)));
        }
        Some(GotLoad::Relaxed(target, add)) if within_1mb(h.addr(0), target) => {
            h.set(0, adr(add.rd, target, h.addr(0)));
            h.set(1, NOP);
        }
        _ => {}
    }
}

/// Turns the GOT load of AdrpLdrGotLdr or AdrpLdrGotStr into a literal
/// load of the slot, if the access goes through the register it loads.
/// Not only the slot but the slot plus the access's offset must be
/// within 1 MiB of the load, and the latter must be 4-aligned.
fn got_literal(h: &mut Hint, slot: u64, got: &LoadStore, ls: &LoadStore) {
    let end = slot + ls.offset;
    if ls.base == got.reg
        && end.is_multiple_of(4)
        && within_1mb(h.addr(1), end)
        && within_1mb(h.addr(1), slot)
    {
        h.set(0, NOP);
        h.set(1, got.to_literal(slot, h.addr(1)));
    }
}

/// AdrpLdrGotLdr: a load through a GOT load. Unrelaxed, the slot may
/// be loaded by a literal load (see got_literal). Relaxed, the target
/// plus the load's offset within 1 MiB of the load becomes one literal
/// load, a target within 1 MiB of the adrp an adr, and the add folds
/// into the load otherwise.
fn loh_adrp_ldr_got_ldr(h: &mut Hint) {
    let Some(ld) = parse_ldst(h.get(2)) else { return };
    match got_load(h) {
        Some(GotLoad::Slot(slot, got)) => got_literal(h, slot, &got, &ld),
        Some(GotLoad::Relaxed(target, add)) if add.rd == ld.base => {
            if ld.has_literal_form()
                && target.is_multiple_of(4)
                && within_1mb(h.addr(2), target + ld.offset)
            {
                h.set(0, NOP);
                h.set(1, NOP);
                h.set(2, ld.to_literal(target + ld.offset, h.addr(2)));
            } else if within_1mb(h.addr(0), target) {
                h.set(0, adr(ld.base, target, h.addr(0)));
                h.set(1, NOP);
            } else if target.is_multiple_of(ld.size) && add.imm + ld.offset < 4096 {
                h.set(1, NOP);
                h.set(2, ld.with_base(add.rn, add.imm + ld.offset));
            }
        }
        _ => {}
    }
}

/// AdrpLdrGotStr: a store through a GOT load, as AdrpLdrGotLdr but
/// for the literal form stores lack, and with the add folded only into
/// a store with no offset of its own.
fn loh_adrp_ldr_got_str(h: &mut Hint) {
    let Some(st) = parse_ldst(h.get(2)).filter(|st| st.is_store) else { return };
    match got_load(h) {
        Some(GotLoad::Slot(slot, got)) => got_literal(h, slot, &got, &st),
        Some(GotLoad::Relaxed(target, add)) if add.rd == st.base => {
            if within_1mb(h.addr(0), target) {
                h.set(0, adr(st.base, target, h.addr(0)));
                h.set(1, NOP);
            } else if target.is_multiple_of(st.size) && st.offset == 0 {
                h.set(1, NOP);
                h.set(2, st.with_base(add.rn, add.imm));
            }
        }
        _ => {}
    }
}

/// Finds a hint's instructions (see ObjectFile::hint_subsec) in a
/// subsection that made it to the output. Returns the subsection's
/// range in the output file with the instructions. A copy folded into
/// another subsection has its hints dropped with it.
fn hint_insns<'a>(
    ctx: &'a Context<impl Target>,
    obj: &ObjectFile,
    addrs: &[u64],
) -> Option<(std::ops::Range<usize>, [HintInsn<'a>; 3])> {
    let id = obj.hint_subsec(&ctx.isecs, addrs)?;
    let isec = &ctx.isecs[id];
    let offset = isec.offset();
    if !isec.is_emitted() || offset == u32::MAX {
        return None;
    }

    let hdr = ctx.chunk_header(isec.output_section()?);
    let rels = isec.rels(&ctx.objs[isec.file as usize]);
    let mut insns = [HintInsn::default(); 3];
    for (insn, &addr) in insns.iter_mut().zip(addrs) {
        let off = addr - isec.input_addr as u64;
        let i = rels.partition_point(|r| (r.offset as u64) < off);
        *insn = HintInsn {
            off: off as usize,
            addr: hdr.addr + offset as u64 + off,
            rel: rels.get(i).filter(|r| r.offset as u64 == off),
        };
    }
    let start = (hdr.fileoff + offset as u64) as usize;
    Some((start..start + isec.size as usize, insns))
}

fn apply_hints(ctx: &Context<impl Target>, buf: &mut [u8]) {
    struct BufPtr(*mut u8);
    unsafe impl Sync for BufPtr {}
    let bufp = BufPtr(buf.as_mut_ptr());
    let bufp = &bufp;

    ctx.objs.par_iter().filter(|obj| obj.is_reachable).for_each(|obj| {
        let apply = |addrs: &[u64], f: fn(&mut Hint)| {
            let Some((range, insns)) = hint_insns(ctx, obj, addrs) else {
                return;
            };

            // SAFETY: a hint rewrites only its own subsection, one
            // no other object's hints name.
            let buf =
                unsafe { std::slice::from_raw_parts_mut(bufp.0.add(range.start), range.len()) };
            f(&mut Hint { obj, buf, insns, n: addrs.len() });
        };

        // AdrpAdrp goes last (see loh_adrp_adrp). Save just those
        // pairs so we only decode the object's hints once.
        let mut pairs = Vec::new();
        for hint in obj.optimization_hints() {
            let addrs = hint.addrs();
            match (hint.kind, addrs.len()) {
                (LOH_ARM64_ADRP_ADRP, 2) => pairs.push([addrs[0], addrs[1]]),
                (LOH_ARM64_ADRP_LDR, 2) => apply(addrs, loh_adrp_ldr),
                (LOH_ARM64_ADRP_ADD_LDR, 3) => apply(addrs, loh_adrp_add_ldr),
                (LOH_ARM64_ADRP_LDR_GOT_LDR, 3) => apply(addrs, loh_adrp_ldr_got_ldr),
                (LOH_ARM64_ADRP_ADD_STR, 3) => apply(addrs, loh_adrp_add_str),
                (LOH_ARM64_ADRP_LDR_GOT_STR, 3) => apply(addrs, loh_adrp_ldr_got_str),
                (LOH_ARM64_ADRP_ADD, 2) => apply(addrs, loh_adrp_add),
                (LOH_ARM64_ADRP_LDR_GOT, 2) => apply(addrs, loh_adrp_ldr_got),
                _ => {}
            }
        }
        for pair in pairs {
            apply(&pair, loh_adrp_adrp);
        }
    });
}

/// Encodes the instructions of a lazy or delay-init helper or stub at
/// `base` that refer to other places, by the index k of the
/// instruction (at base + 4k).
struct HelperInsn {
    base: u64,
}

impl HelperInsn {
    fn pc(&self, k: usize) -> u64 {
        self.base + k as u64 * 4
    }

    /// adrp xRD, target@PAGE
    fn adrp(&self, k: usize, rd: u32, target: u64) -> u32 {
        0x9000_0000 | rd | page_offset(target, self.pc(k))
    }

    /// add xRD, xRD, target@PAGEOFF
    fn add(&self, rd: u32, target: u64) -> u32 {
        0x9100_0000 | rd << 5 | rd | (target as u32 & 0xfff) << 10
    }

    /// ldr xRT, [xRT, target@PAGEOFF]
    fn ldr(&self, rt: u32, target: u64) -> u32 {
        0xf940_0000 | rt << 5 | rt | (bits(target, 11, 3) as u32) << 10
    }

    /// ldr wRT, [xRT, target@PAGEOFF]
    fn ldr_w(&self, rt: u32, target: u64) -> u32 {
        0xb940_0000 | rt << 5 | rt | (bits(target, 11, 2) as u32) << 10
    }

    /// b target
    fn b(&self, k: usize, target: u64) -> u32 {
        0x1400_0000 | (target.wrapping_sub(self.pc(k)) >> 2) as u32 & B_IMM
    }

    /// bl target
    fn bl(&self, k: usize, target: u64) -> u32 {
        0x9400_0000 | (target.wrapping_sub(self.pc(k)) >> 2) as u32 & B_IMM
    }

    /// A load helper's last instruction, instruction k: ret, or in a
    /// site's own helper a branch back past the site's adrp (see
    /// LazyUse::Load).
    fn ret_or_back(&self, ctx: &Context<impl Target>, k: usize, site: Option<(u32, u32)>) -> u32 {
        match site {
            None => 0xd65f_03c0,
            Some((isec, off)) => self.b(k, ctx.isecs[isec as usize].addr(ctx) + off as u64 + 4),
        }
    }
}

/// Writes instructions one after another from the start of `loc`.
fn write_code(loc: &mut [u8], code: &[u32]) {
    for (loc, &insn) in loc.as_chunks_mut::<4>().0.iter_mut().zip(code) {
        *loc = insn.to_le_bytes();
    }
}

/// A dlopen helper, but for instructions 16-17 (adrp/add x0 of the
/// install name), 19 (bl dlopen) and 20-21 (adrp/add x1 of the flag).
const DLOPEN_HELPER: [u32; 40] = [
    0xd104_83ff, // sub sp, sp, #0x120
    0xa900_03e1, // stp x1, x0, [sp]
    0xa901_0be3, // stp x3, x2, [sp, #0x10]
    0xa902_13e5,
    0xa903_1be7,
    0xa904_23e9,
    0xa905_2beb,
    0xa906_33ed,
    0xa907_3bef,
    0xa908_43f1, // stp x17, x16, [sp, #0x80]
    0xad04_83e1, // stp q1, q0, [sp, #0x90]
    0xad05_8be3,
    0xad06_93e5,
    0xad07_9be7, // stp q7, q6, [sp, #0xf0]
    0xa911_7bfd, // stp x29, x30, [sp, #0x110]
    0x9104_83fd, // add x29, sp, #0x120
    0,
    0,
    0xd280_0001, // mov x1, #0
    0,
    0,
    0,
    0x5280_0020, // mov w0, #1
    0x889f_fc20, // stlr w0, [x1]
    0xad47_9be7, // ldp q7, q6, [sp, #0xf0]
    0xad46_93e5,
    0xad45_8be3,
    0xad44_83e1,
    0xa948_43f1, // ldp x17, x16, [sp, #0x80]
    0xa947_3bef,
    0xa946_33ed,
    0xa945_2beb,
    0xa944_23e9,
    0xa943_1be7,
    0xa942_13e5,
    0xa941_0be3,
    0xa940_03e1, // ldp x1, x0, [sp]
    0xa951_7bfd, // ldp x29, x30, [sp, #0x110]
    0x9104_83ff, // add sp, sp, #0x120
    0xd65f_03c0, // ret
];

/// Jump through a GOT slot. An arm64e stub authenticates the target
/// with the address of the slot, so it needs that address in x17.
fn write_stub<const AUTH: bool>(buf: &mut [u8], slot: u64, pc: u64) {
    if AUTH {
        // adrp x17, slot@PAGE; add x17, x17, slot@PAGEOFF
        // ldr x16, [x17]; braa x16, x17
        write_ul32(buf, 0x9000_0011 | page_offset(slot, pc));
        write_ul32(&mut buf[4..], 0x9100_0231 | ((slot as u32 & 0xfff) << 10));
        write_ul32(&mut buf[8..], 0xf940_0230);
        write_ul32(&mut buf[12..], 0xd71f_0a11);
    } else {
        // adrp x16, slot@PAGE; ldr x16, [x16, slot@PAGEOFF]; br x16
        write_ul32(buf, 0x9000_0010 | page_offset(slot, pc));
        write_ul32(&mut buf[4..], 0xf940_0210 | (bits(slot, 11, 3) as u32) << 10);
        write_ul32(&mut buf[8..], 0xd61f_0200);
    }
}

impl<const AUTH: bool> Target for Arm64<AUTH> {
    const NAME: &'static str = if AUTH { "arm64e" } else { "arm64" };
    const ARM64E: bool = AUTH;
    const CPUTYPE: u32 = CPU_TYPE_ARM64;
    const CPUSUBTYPE: u32 =
        if AUTH { CPU_SUBTYPE_ARM64E | CPU_SUBTYPE_PTRAUTH_ABI } else { CPU_SUBTYPE_ARM64_ALL };
    const PAGE_SIZE: u64 = 16384;
    const STUB_SIZE: u64 = if AUTH { 16 } else { 12 };
    const STUB_HELPER_HEADER_SIZE: u64 = 24;
    const STUB_HELPER_ENTRY_SIZE: u64 = 12;
    const UNWIND_MODE_DWARF: u32 = UNWIND_ARM64_MODE_DWARF;
    const OBJC_STUB_SIZE: u64 = 32;
    const OBJC_SMALL_STUB_SIZE: u64 = 12;
    const LAZY_HELPERS_P2ALIGN: u32 = 2;
    const LAZY_CALL_OWN_SLOT: bool = false;
    const DELAY_STUB_SIZE: u64 = 40;
    const DLOPEN_HELPER_SIZE: u32 = 160;
    const DELAY_P2ALIGN: u32 = 2;
    const BRANCH_RANGE: u64 = 1 << 28;
    const THUNK_SIZE: u64 = 12;
    const RELOC_UNSIGNED: u8 = ARM64_RELOC_UNSIGNED;
    const RELOC_SUBTRACTOR: u8 = ARM64_RELOC_SUBTRACTOR;
    const RELOC_GOTPC: u8 = ARM64_RELOC_POINTER_TO_GOT;
    const RELOC_BRANCH: u8 = ARM64_RELOC_BRANCH26;
    const RELOC_GOT_LOADS: &'static [u8] = &[
        ARM64_RELOC_GOT_LOAD_PAGE21,
        ARM64_RELOC_GOT_LOAD_PAGEOFF12,
        ARM64_RELOC_TLVP_LOAD_PAGE21,
        ARM64_RELOC_TLVP_LOAD_PAGEOFF12,
    ];
    const RELOC_ADDEND: u8 = ARM64_RELOC_ADDEND;
    const SPLIT_PCREL_KINDS: &'static [u8] =
        &[DYLD_CACHE_ADJ_V2_ARM64_ADRP, DYLD_CACHE_ADJ_V2_ARM64_OFF12];
    const STUB_REF_OFF: u64 = 0;
    const STUB_HELPER_REF_OFFS: [u64; 2] = [0, 12];
    const OBJC_STUB_REF_OFFS: [u64; 2] = [0, 8];
    // ARM_THREAD_STATE64: x0..x28, fp, lr, sp, then pc.
    const THREAD_STATE_FLAVOR: u32 = 6;
    const THREAD_STATE_COUNT: u32 = 68;
    const THREAD_STATE_SP_OFFSET: usize = 31 * 8;
    const THREAD_STATE_PC_OFFSET: usize = 32 * 8;

    fn image_cpusubtype(ctx: &Context<Self>) -> u32 {
        // On macOS ld-prime marks dynamic executables as arm64e.v1.
        // Their dylibs and bundles must still be arm64e.v0.
        let args = &ctx.args;
        if !AUTH {
            Self::CPUSUBTYPE
        } else if args.kernel || args.is_kext() {
            Self::CPUSUBTYPE | (1 << 30) // kernel ABI
        } else if args.output_type == MH_EXECUTE
            && !args.static_link
            && args.platform == PLATFORM_MACOS
        {
            Self::CPUSUBTYPE | (1 << 24)
        } else {
            Self::CPUSUBTYPE
        }
    }

    fn relocatable_needs_addend(ty: u8) -> bool {
        // Instruction-patching relocations can't embed an addend; data
        // relocations keep it in the relocated bytes.
        !matches!(
            ty,
            ARM64_RELOC_UNSIGNED | ARM64_RELOC_SUBTRACTOR | ARM64_RELOC_AUTHENTICATED_POINTER
        )
    }

    // No hints are applied to an image bound for the dyld shared cache
    // (resolve_shared_region sets -ignore_optimization_hints): on arm64
    // such an image records split-seg info v2, which lets the cache
    // builder move segments apart, out of the 1 MiB reach a rewrite
    // relies on.
    fn apply_optimization_hints(ctx: &Context<Self>, buf: &mut [u8]) {
        if !ctx.args.ignore_optimization_hints {
            apply_hints(ctx, buf);
        }
    }

    fn split_ref(ty: u8) -> SplitRef {
        match ty {
            ARM64_RELOC_SUBTRACTOR => SplitRef::Subtractor,
            ARM64_RELOC_PAGE21 | ARM64_RELOC_GOT_LOAD_PAGE21 | ARM64_RELOC_TLVP_LOAD_PAGE21 => {
                SplitRef::Page
            }
            ARM64_RELOC_PAGEOFF12
            | ARM64_RELOC_GOT_LOAD_PAGEOFF12
            | ARM64_RELOC_TLVP_LOAD_PAGEOFF12 => SplitRef::PageOff,
            ARM64_RELOC_BRANCH26 => SplitRef::Branch26,
            ARM64_RELOC_POINTER_TO_GOT => SplitRef::PcRel32,
            _ => SplitRef::Pointer,
        }
    }

    // An adrp+ldr GOT load relaxes as one: the adrp keeps its shape and
    // the ldr (of 64 or 32 bits) becomes an add. So an adrp of a slot
    // is a GOT load's if the ldr under it is (see fold_objc_classrefs);
    // an add under it takes the slot's address.
    fn got_load_form(ty: u8, data: &[u8], offset: u32) -> Option<u8> {
        match ty {
            ARM64_RELOC_PAGE21 => Some(ARM64_RELOC_GOT_LOAD_PAGE21),
            ARM64_RELOC_PAGEOFF12 if is_ldr_imm(read_ul32(&data[offset as usize..])) => {
                Some(ARM64_RELOC_GOT_LOAD_PAGEOFF12)
            }
            _ => None,
        }
    }

    fn page_pair_half(ty: u8) -> Option<bool> {
        match ty {
            ARM64_RELOC_PAGE21 | ARM64_RELOC_GOT_LOAD_PAGE21 => Some(true),
            ARM64_RELOC_PAGEOFF12 | ARM64_RELOC_GOT_LOAD_PAGEOFF12 => Some(false),
            _ => None,
        }
    }

    fn write_stubs(ctx: &Context<Self>, addr: u64, buf: &mut [u8]) {
        for (i, &sym) in ctx.stubs.symbols.iter().enumerate() {
            let off = stubs::entry_offset::<Self>(i as u32);
            let ent = &mut buf[off as usize..];
            let ent_addr = addr + off;
            let ptr_addr = ctx.symbols[sym].stub_ptr_addr(ctx, i);
            if !adrp_reaches(ptr_addr, ent_addr) {
                error!(
                    "stub for {}: ADRP out of range, from 0x{ent_addr:08X} to its pointer at 0x{ptr_addr:08X}",
                    ctx.symbols[sym]
                );
            }

            write_stub::<AUTH>(ent, ptr_addr, ent_addr);
        }
    }

    fn write_stub_helper(ctx: &Context<Self>, addr: u64, buf: &mut [u8]) {
        // The header, as ld64 emits it:
        //   adrp x17, __dyld_private@PAGE
        //   add  x17, x17, __dyld_private@PAGEOFF
        //   stp  x16, x17, [sp, #-16]!
        //   adrp x16, dyld_stub_binder@GOTPAGE
        //   ldr  x16, [x16, dyld_stub_binder@GOTPAGEOFF]
        //   br   x16
        let private = ctx.isecs[ctx.stub_helper.dyld_private_isec as usize].addr(ctx);
        let binder = ctx.symbols[ctx.stub_helper.dyld_stub_binder.unwrap()].got_addr(ctx);
        write_ul32(&mut buf[0..], 0x9000_0011 | page_offset(private, addr));
        write_ul32(&mut buf[4..], 0x9100_0231 | ((private as u32 & 0xfff) << 10));
        write_ul32(&mut buf[8..], 0xa9bf_47f0);
        write_ul32(&mut buf[12..], 0x9000_0010 | page_offset(binder, addr + 12));
        write_ul32(&mut buf[16..], 0xf940_0210 | (bits(binder, 11, 3) as u32) << 10);
        write_ul32(&mut buf[20..], 0xd61f_0200);
        // Each entry: ldr w16, #8 (the lazy-bind offset that follows);
        // b header; .long offset.
        let lazy_offsets = &ctx.lazy_bind_info.offsets[..ctx.stubs.lazy.len()];
        for (i, &lazy_off) in lazy_offsets.iter().enumerate() {
            let off = stub_helper::entry_offset(ctx, i as u32) as usize;
            let ent_addr = addr + off as u64;
            write_ul32(&mut buf[off..], 0x1800_0050);
            let rel = addr.wrapping_sub(ent_addr + 4) as i64 >> 2;
            write_ul32(&mut buf[off + 4..], 0x1400_0000 | (rel as u32 & 0x03ff_ffff));
            write_ul32(&mut buf[off + 8..], lazy_off);
        }
    }

    fn write_objc_stubs(ctx: &Context<Self>, addr: u64, buf: &mut [u8]) {
        if ctx.args.objc_stubs_small {
            let msgsend = ctx.symbols[ctx.objc_stubs.msgsend_sym.unwrap()].branch_target_addr(ctx);
            for i in 0..ctx.objc_stubs.symbols.len() {
                let off = objc_stubs::entry_offset(ctx, i as u32);
                let ent = &mut buf[off as usize..];
                let ent_addr = addr + off;
                let sel_addr = ctx.objc_stubs.selref_addr(ctx, i);

                // adrp x1, sel@PAGE; ldr x1, [x1, sel@PAGEOFF]
                // b _objc_msgSend
                write_ul32(&mut ent[0..], 0x9000_0001 | page_offset(sel_addr, ent_addr));
                write_ul32(&mut ent[4..], 0xf940_0021 | (bits(sel_addr, 11, 3) as u32) << 10);
                let disp = msgsend.wrapping_sub(ent_addr + 8);
                write_ul32(&mut ent[8..], 0x1400_0000 | (disp >> 2) as u32 & B_IMM);
            }
            return;
        }

        let msgsend_got = ctx.objc_msgsend_got_addr();
        for i in 0..ctx.objc_stubs.symbols.len() {
            let off = objc_stubs::entry_offset(ctx, i as u32);
            let ent = &mut buf[off as usize..];
            let ent_addr = addr + off;
            let sel_addr = ctx.objc_stubs.selref_addr(ctx, i);

            // adrp x1, sel@PAGE; ldr x1, [x1, sel@PAGEOFF]
            write_ul32(&mut ent[0..], 0x9000_0001 | page_offset(sel_addr, ent_addr));
            write_ul32(&mut ent[4..], 0xf940_0021 | (bits(sel_addr, 11, 3) as u32) << 10);
            write_stub::<AUTH>(&mut ent[8..], msgsend_got, ent_addr + 8);
            if !AUTH {
                write_ul32(&mut ent[20..], 0xd420_0020);
            }
            write_ul32(&mut ent[24..], 0xd420_0020);
            write_ul32(&mut ent[28..], 0xd420_0020);
        }
    }

    fn write_lazy_helpers(ctx: &Context<Self>, addr: u64, buf: &mut [u8]) {
        let lazy_load = ctx.symbols[ctx.lazy_helpers.dyld_lazy_load.unwrap()].stub_addr(ctx);
        let header = ctx.mach_header.hdr.addr;
        for h in &ctx.lazy_helpers.helpers {
            let insn = HelperInsn { base: addr + h.offset as u64 };
            let flag = ctx.isecs[h.flag as usize].addr(ctx);
            let slot = ctx.lazy_load_got.slot_addr(h.slot);
            // From instruction k: __dyld_lazy_load(&flag, mach header),
            // by which dyld finds the dylib's record.
            let call = |k: usize| {
                [
                    insn.adrp(k, 0, flag),
                    insn.add(0, flag),
                    insn.adrp(k + 2, 1, header),
                    insn.add(1, header),
                    insn.bl(k + 4, lazy_load),
                ]
            };
            let code: [u32; 16] = match h.kind {
                //    adrp x16, flag@PAGE; ldr w16, [x16, flag@PAGEOFF]
                //    cbz w16, 1f
                // 2: adrp x16, slot@PAGE; ldr x16, [x16, slot@PAGEOFF]
                //    br x16
                // 1: stp x1, x0, [sp, #-16]!; stp x29, x30, [sp, #-16]!
                //    (the call); ldp x29, x30, [sp], #16
                //    ldp x1, x0, [sp], #16; b 2b
                LazyUse::Call => {
                    let [c0, c1, c2, c3, c4] = call(8);
                    [
                        insn.adrp(0, 16, flag),
                        insn.ldr_w(16, flag),
                        0x3400_0090,
                        insn.adrp(3, 16, slot),
                        insn.ldr(16, slot),
                        0xd61f_0200,
                        0xa9bf_03e1,
                        0xa9bf_7bfd,
                        c0,
                        c1,
                        c2,
                        c3,
                        c4,
                        0xa8c1_7bfd,
                        0xa8c1_03e1,
                        insn.b(15, insn.pc(3)),
                    ]
                }
                //    adrp xN, flag@PAGE; ldr wN, [xN, flag@PAGEOFF]
                //    cbnz wN, 1f
                //    stp x1, x0, [sp, #-16]!; stp x16, x17, [sp, #-16]!
                //    stp x29, x30, [sp, #-16]!; (the call)
                //    ldp x29, x30, [sp], #16; ldp x16, x17, [sp], #16
                //    ldp x1, x0, [sp], #16
                // 1: adrp xN, slot@PAGE; ret (or b back past the adrp)
                LazyUse::Load { reg, site } => {
                    let [c0, c1, c2, c3, c4] = call(6);
                    let rd = reg as u32;
                    [
                        insn.adrp(0, rd, flag),
                        insn.ldr_w(rd, flag),
                        0x3500_0180 | rd,
                        0xa9bf_03e1,
                        0xa9bf_47f0,
                        0xa9bf_7bfd,
                        c0,
                        c1,
                        c2,
                        c3,
                        c4,
                        0xa8c1_7bfd,
                        0xa8c1_47f0,
                        0xa8c1_03e1,
                        insn.adrp(14, rd, slot),
                        insn.ret_or_back(ctx, 15, site),
                    ]
                }
                LazyUse::Cmp => unreachable!(),
            };
            write_code(&mut buf[h.offset as usize..], &code);
        }
    }

    fn lazy_helper_size(_kind: LazyUse) -> u32 {
        64
    }

    //    adrp x16, flag@PAGE; add x16, x16, flag@PAGEOFF; ldar w16, [x16]
    //    cbnz w16, 1f
    //    stp x29, x30, [sp, #-16]!; bl dlopen helper; ldp x29, x30, [sp], #16
    // 1: adrp x16, slot@PAGE; ldr x16, [x16, slot@PAGEOFF]; br x16
    fn write_delay_stubs(ctx: &Context<Self>, addr: u64, buf: &mut [u8]) {
        for (i, stub) in ctx.delay_init.stubs.iter().enumerate() {
            let off = delay_init::stub_offset::<Self>(i as u32) as usize;
            let insn = HelperInsn { base: addr + off as u64 };
            let flag =
                ctx.isecs[ctx.delay_init.dlopens[stub.dlopen as usize].flag as usize].addr(ctx);
            let helper = ctx.delay_init.dlopen_helper_addr(stub.dlopen as usize);
            let slot = ctx.got.slot_addr(stub.got as usize);
            let code = [
                insn.adrp(0, 16, flag),
                insn.add(16, flag),
                0x88df_fe10,
                0x3500_0090,
                0xa9bf_7bfd,
                insn.bl(5, helper),
                0xa8c1_7bfd,
                insn.adrp(7, 16, slot),
                insn.ldr(16, slot),
                0xd61f_0200,
            ];
            write_code(&mut buf[off..], &code);
        }
    }

    //    adrp xN, flag@PAGE; add xN, xN, flag@PAGEOFF; ldar wN, [xN]
    //    cbnz wN, 1f
    //    stp x29, x30, [sp, #-16]!; bl dlopen helper; ldp x29, x30, [sp], #16
    // 1: adrp xN, slot@PAGE; ret (or b back past the adrp)
    //
    // A dlopen helper calls dlopen(install name, 0) with the argument
    // and scratch registers x0-x17 and q0-q7 saved, then sets the flag
    // with a store-release.
    fn write_delay_helper(ctx: &Context<Self>, addr: u64, buf: &mut [u8]) {
        let delay = &ctx.delay_init;
        for h in &delay.helpers {
            let DelayUse::Load { reg, site } = h.kind else { unreachable!() };
            let (insn, rd) = (HelperInsn { base: addr + h.offset as u64 }, reg as u32);
            let flag = ctx.isecs[delay.dlopens[h.dlopen as usize].flag as usize].addr(ctx);
            let helper = delay.dlopen_helper_addr(h.dlopen as usize);
            let slot = ctx.symbols[h.sym].got_addr(ctx);
            let code = [
                insn.adrp(0, rd, flag),
                insn.add(rd, flag),
                0x88df_fc00 | rd << 5 | rd,
                0x3500_0080 | rd,
                0xa9bf_7bfd,
                insn.bl(5, helper),
                0xa8c1_7bfd,
                insn.adrp(7, rd, slot),
                insn.ret_or_back(ctx, 8, site),
            ];
            write_code(&mut buf[h.offset as usize..], &code);
        }
        for d in &delay.dlopens {
            let insn = HelperInsn { base: addr + d.offset as u64 };
            let (name, flag) =
                (ctx.isecs[d.string as usize].addr(ctx), ctx.isecs[d.flag as usize].addr(ctx));
            let dlopen = ctx.symbols[delay.dlopen_sym.unwrap()].stub_addr(ctx);
            let mut code = DLOPEN_HELPER;
            code[16] = insn.adrp(16, 0, name);
            code[17] = insn.add(0, name);
            code[19] = insn.bl(19, dlopen);
            code[20] = insn.adrp(20, 1, flag);
            code[21] = insn.add(1, flag);
            write_code(&mut buf[d.offset as usize..], &code);
        }
    }

    fn delay_helper_size(_kind: DelayUse) -> u32 {
        36
    }

    fn delay_refs(code: DelayCode) -> &'static [(u32, u8, DelayTarget)] {
        use DelayTarget::*;
        const ADRP: u8 = DYLD_CACHE_ADJ_V2_ARM64_ADRP;
        const OFF12: u8 = DYLD_CACHE_ADJ_V2_ARM64_OFF12;
        const BR26: u8 = DYLD_CACHE_ADJ_V2_ARM64_BR26;
        match code {
            DelayCode::Stub => &[
                (0, ADRP, Flag),
                (4, OFF12, Flag),
                (20, BR26, DlopenHelper),
                (28, ADRP, Slot),
                (32, OFF12, Slot),
            ],
            DelayCode::Helper(_) => &[
                (0, ADRP, Flag),
                (4, OFF12, Flag),
                (20, BR26, DlopenHelper),
                (28, ADRP, Slot),
                (32, BR26, Site),
            ],
            DelayCode::Dlopen => &[
                (64, ADRP, Name),
                (68, OFF12, Name),
                (76, BR26, Dlopen),
                (80, ADRP, Flag),
                (84, OFF12, Flag),
            ],
        }
    }

    fn lazy_helper_refs(kind: LazyUse) -> &'static [(u32, u8, LazyTarget)] {
        use LazyTarget::*;
        const ADRP: u8 = DYLD_CACHE_ADJ_V2_ARM64_ADRP;
        const OFF12: u8 = DYLD_CACHE_ADJ_V2_ARM64_OFF12;
        const BR26: u8 = DYLD_CACHE_ADJ_V2_ARM64_BR26;
        match kind {
            LazyUse::Call => &[
                (0, ADRP, Flag),
                (4, OFF12, Flag),
                (12, ADRP, Slot),
                (16, OFF12, Slot),
                (32, ADRP, Flag),
                (36, OFF12, Flag),
                (40, ADRP, Header),
                (44, OFF12, Header),
                (48, BR26, LazyLoad),
            ],
            LazyUse::Load { site, .. } => {
                // The last entry is the branch back to the site, if the
                // helper has one.
                let refs = &[
                    (0, ADRP, Flag),
                    (4, OFF12, Flag),
                    (24, ADRP, Flag),
                    (28, OFF12, Flag),
                    (32, ADRP, Header),
                    (36, OFF12, Header),
                    (40, BR26, LazyLoad),
                    (56, ADRP, Slot),
                    (60, BR26, Site),
                ];
                if site.is_some() { refs } else { &refs[..8] }
            }
            LazyUse::Cmp => unreachable!(),
        }
    }

    fn lazy_ref(r: &Reloc, _data: &[u8]) -> crate::arch::LazyRef {
        use crate::arch::LazyRef;
        match r.ty {
            ARM64_RELOC_BRANCH26 => LazyRef::Call,
            ARM64_RELOC_GOT_LOAD_PAGE21 => LazyRef::Load,
            ARM64_RELOC_GOT_LOAD_PAGEOFF12 => LazyRef::Slot,
            _ => LazyRef::Unsupported,
        }
    }

    // The adrp's register. ld-prime takes code whose link register is
    // saved - a frame record stored (stp x29, x30, [sp...], of any
    // addressing form) before the adrp in its subsection - to be free to
    // call the helper; other code branches to a helper of its own.
    fn lazy_load_site(data: &[u8], offset: u32) -> (u8, bool) {
        let reg = read_ul32(&data[offset as usize..]) & 0x1f;
        let (insns, _) = data[..offset as usize].as_chunks::<4>();
        let framed =
            insns.iter().any(|&insn| u32::from_le_bytes(insn) & 0x3c40_7fff == 0x2800_7bfd);
        (reg as u8, !framed)
    }

    fn lazy_register_name(reg: u8) -> String {
        format!("x{reg}")
    }

    fn write_thunk(
        ctx: &Context<Self>,
        addr: u64,
        syms: &[crate::symbol::SymbolId],
        buf: &mut [u8],
    ) {
        for (i, &sym) in syms.iter().enumerate() {
            let ent = &mut buf[i * 12..];
            let ent_addr = addr + i as u64 * 12;
            let target = ctx.symbols[sym].branch_target_addr(ctx);

            // adrp x16, target@PAGE; add x16, x16, target@PAGEOFF; br x16
            write_ul32(&mut ent[0..], 0x9000_0010 | page_offset(target, ent_addr));
            write_ul32(&mut ent[4..], 0x9100_0210 | (bits(target, 11, 0) as u32) << 10);
            write_ul32(&mut ent[8..], 0xd61f_0200);
        }
    }

    fn read_relocs(
        file_name: &Path,
        sections: &[MachSection],
        hdr: &MachSection,
        contents: &[u8],
        rels: &[MachRel],
        large_addends: &mut Vec<i64>,
    ) -> Vec<Reloc> {
        let mut vec = Vec::with_capacity(rels.len());
        let mut i = 0;

        while i < rels.len() {
            // A Mach-O relocation doesn't contain an addend. UNSIGNED
            // relocs have addends in the relocated field. Addends for
            // other types of relocations are specified by prepending an
            // ADDEND reloc, whose address ld-prime takes for the pair's.
            let offset = rels[i].offset.get();
            let loc = &contents[offset as usize..];
            let mut addend = 0;
            if rels[i].ty() == ARM64_RELOC_ADDEND {
                addend = sign_extend(rels[i].idx() as u64, 24);
                i += 1;
            }

            let r = &rels[i];
            check_reloc::<AUTH>(file_name, hdr, rels, i, loc);
            if r.ty() == ARM64_RELOC_AUTHENTICATED_POINTER {
                // The upper half goes straight into the chain. Its
                // next and bind fields must be clear for the writer.
                let auth = read_ul32(&loc[4..]);
                if auth >> 31 == 0 {
                    crate::arch::bad_reloc(
                        file_name,
                        hdr,
                        r,
                        "content should have 1 in the high bit",
                    );
                }
                if auth & 0x7ff8_0000 != 0 {
                    crate::arch::bad_reloc(
                        file_name,
                        hdr,
                        r,
                        "content should have 0's in bits 51..62",
                    );
                }
                addend = read_ul32(loc) as i32 as i64;
            } else if r.ty() == ARM64_RELOC_UNSIGNED {
                addend = match r.p2size() {
                    2 => i32::from_le_bytes(loc[..4].try_into().unwrap()) as i64,
                    _ => i64::from_le_bytes(loc[..8].try_into().unwrap()),
                };
            }
            let is_subtracted = i > 0 && rels[i - 1].ty() == ARM64_RELOC_SUBTRACTOR;

            // A relocation refers to either a symbol or a section. Only
            // an UNSIGNED can be section-relative, and it holds the
            // target's address.
            let (target, addend) = if r.is_extern() {
                (RelocTarget::Sym(r.idx()), addend)
            } else {
                section_target(file_name, sections, r, addend as u64)
            };

            let mut rel =
                Reloc::new(offset, r.ty(), 1 << r.p2size(), r.is_pcrel(), is_subtracted, target);
            rel.set_addend(addend, large_addends);
            vec.push(rel);
            i += 1;
        }
        vec
    }

    fn scan_relocations(ctx: &Context<Self>, isec: &InputSection) {
        let file = &ctx.objs[isec.file as usize];
        for rel in isec.rels(file) {
            let Some(id) = rel.sym(file) else { continue };
            let sym = &ctx.symbols[id];
            // A lazy dylib's symbols take no stub or GOT slot; the image
            // reaches them through the helpers of
            // lazy_load::create_lazy_loads.
            if sym.is_lazy_import(ctx) {
                continue;
            }

            // Thread-locals live behind __thread_vars descriptors, so the
            // reference kind must agree with the symbol: a TLV load of
            // ordinary data would treat the variable's bytes as a
            // descriptor, and an ordinary load of a TLV would read the
            // descriptor as data. ld64 rejects both directions.
            let is_tlv_reloc =
                matches!(rel.ty, ARM64_RELOC_TLVP_LOAD_PAGE21 | ARM64_RELOC_TLVP_LOAD_PAGEOFF12);
            if is_tlv_reloc != sym.is_tlv(ctx) {
                error!("illegal thread local variable reference to regular symbol `{sym}`");
            }

            match rel.ty {
                // A call to a symbol dyld binds - an import or an
                // interposable export - or resolves by weak lookup goes
                // through its stub; a delay-init dylib's, through its
                // stub of delay_init::create_delay_init instead.
                ARM64_RELOC_BRANCH26 => {
                    if !sym.is_delay_import(ctx)
                        && (sym.binds_as_import(ctx) || sym.binds_weak_lookup(ctx))
                    {
                        sym.add_flags(NEEDS_STUB);
                    }
                }
                // A GOT load of a symbol dyld doesn't fill relaxes and
                // needs no slot. So does a TLV load, to the descriptor's
                // address; one dyld must fill - an imported thread-local,
                // or a weak one coalesced across images (C++'s inline
                // thread_local) - goes through an ordinary __got entry,
                // as in ld-prime (no __thread_ptrs section).
                ARM64_RELOC_GOT_LOAD_PAGE21
                | ARM64_RELOC_GOT_LOAD_PAGEOFF12
                | ARM64_RELOC_TLVP_LOAD_PAGE21
                | ARM64_RELOC_TLVP_LOAD_PAGEOFF12 => {
                    if !sym.can_relax_got(ctx) {
                        sym.add_flags(NEEDS_GOT);
                    }
                }
                ARM64_RELOC_POINTER_TO_GOT => sym.add_flags(NEEDS_GOT),
                _ => {}
            }
        }
    }

    fn apply_reloc_alloc(
        ctx: &Context<Self>,
        rels: &[Reloc],
        isec_id: usize,
        base: u64,
        buf: &mut [u8],
    ) {
        let isec = &ctx.isecs[isec_id];
        let file = &ctx.objs[isec.file as usize];
        let mut i = 0;
        while i < rels.len() {
            let r = &rels[i];
            let loc = &mut buf[r.offset as usize..];
            let s = r.addr(ctx, file);
            let a = r.addend(file);
            let p = base + r.offset as u64;

            match r.ty {
                // The chained fixup carries the authentication data.
                // Both kinds of rebase need the same target address here.
                ARM64_RELOC_UNSIGNED | ARM64_RELOC_AUTHENTICATED_POINTER => {
                    isec.check_text_reloc(ctx, isec_id, rels, i, p);
                    // An imported symbol's address is written by dyld,
                    // via a bind record (an interposable export's too).
                    let imported =
                        r.sym(file).is_some_and(|id| ctx.symbols[id].binds_as_import(ctx));
                    if imported {
                        // The slot is filled by dyld.
                    } else if r.refers_to_tls(ctx, file) {
                        // A TLV descriptor's offset is relative to the
                        // TLS template image (see tls.rs).
                        write_ul64(loc, s.wrapping_add_signed(a).wrapping_sub(ctx.tls_begin));
                    } else {
                        // Only a SUBTRACTOR's pair is 4 bytes long.
                        write_ul64(loc, s.wrapping_add_signed(a));
                    }
                }
                ARM64_RELOC_SUBTRACTOR => {
                    // A SUBTRACTOR relocation is always followed by an
                    // UNSIGNED relocation of its size. They work as a
                    // pair to materialize a relative address between two
                    // locations.
                    i += 1;
                    let val = rels[i]
                        .addr(ctx, file)
                        .wrapping_add_signed(rels[i].addend(file))
                        .wrapping_sub(s);
                    if r.size == 4 {
                        write_ul32(loc, val as u32);
                    } else {
                        write_ul64(loc, val);
                    }
                }
                ARM64_RELOC_BRANCH26 => {
                    // A DTrace probe site does nothing (see dtrace).
                    if let Some(insn) = dtrace_site_insn(ctx, file, r) {
                        write_ul32(loc, insn);
                        i += 1;
                        continue;
                    }
                    let sym = r.sym(file);
                    let s = match sym {
                        Some(id) => ctx.symbols[id].branch_target_addr(ctx),
                        None => s,
                    };
                    let t = s.wrapping_add_signed(a);
                    let mut val = t.wrapping_sub(p) as i64;
                    if !(-(1 << 27)..1 << 27).contains(&val) {
                        // Out of reach: branch through one of the
                        // symbol's thunk entries that is within reach of
                        // here (mold's thunk_addrs lookup) - if its ADRP
                        // reaches the target. ld-prime has no island
                        // either for a target more than 4 GiB away. An
                        // entry jumps to its symbol, so a branch with an
                        // addend can't take one (ld-prime's branches to
                        // its island plus the addend, past the island).
                        let thunk = sym
                            .filter(|_| a == 0)
                            .and_then(|sym| ctx.symbols[sym].thunk_addr(ctx, p));
                        match thunk {
                            Some(thunk) if adrp_reaches(t, thunk) => {
                                val = thunk.wrapping_sub(p) as i64
                            }
                            _ => {
                                let name = r.target_name(ctx, file);
                                let name = display(&name);
                                let msg = format_args!(
                                    "B/BL out of range (displacement={val}, max is +/-128MB), \
                                     from 0x{p:08X} to 0x{t:08X} ('{name}')"
                                );
                                isec.fixup_error(ctx, r.offset, msg);
                            }
                        }
                    }
                    write_ul32(loc, (read_ul32(loc) & !B_IMM) | bits(val as u64, 27, 2) as u32);
                }
                ARM64_RELOC_PAGE21 => {
                    if isec.target_has_address(ctx, r) {
                        check_adrp(ctx, isec, r, p, s.wrapping_add_signed(a));
                        write_adrp(loc, s.wrapping_add_signed(a), p);
                    }
                }
                // (ld-prime checks the alignment only of an offset
                // whose adrp it hasn't paired with it, and truncates
                // the others.)
                ARM64_RELOC_PAGEOFF12 => {
                    if isec.target_has_address(ctx, r)
                        && let Err(size) = write_add_ldst(loc, s.wrapping_add_signed(a))
                    {
                        report_ldst_alignment(ctx, isec, r, size);
                    }
                }
                // A GOT load of a lazy or delay-init dylib's symbol calls
                // its load helper in place of the adrp, or in frameless
                // code branches to one of its own (see LazyUse::Load and
                // DelayUse::Load). The ldr then loads from the lazy
                // helper's slot, or the symbol's __got slot.
                ARM64_RELOC_GOT_LOAD_PAGE21
                    if let Some((helper, own)) = lazy_helpers::load_helper(ctx, isec_id, r)
                        .or_else(|| delay_init::load_helper(ctx, isec_id, r)) =>
                {
                    let op = if own { 0x1400_0000 } else { 0x9400_0000 };
                    write_ul32(loc, op | bits(helper.wrapping_sub(p), 27, 2) as u32);
                }
                // A GOT load of a local symbol relaxes to computing the
                // address directly, as ld-prime relaxes one unless dyld
                // fills the slot (can_relax_got): the adrp retargets
                // from the slot's page to the symbol's, and the ldr
                // becomes "add Xn, Xm, #pageoff". So does a TLV load of a
                // thread-local nothing binds at run time, to its
                // __thread_vars descriptor. Other loads keep loading the
                // address from __got.
                ARM64_RELOC_GOT_LOAD_PAGE21 | ARM64_RELOC_TLVP_LOAD_PAGE21 => {
                    let id = r.sym(file).unwrap();
                    let t = if ctx.symbols[id].can_relax_got(ctx) {
                        s
                    } else {
                        ctx.symbols[id].got_addr(ctx)
                    };
                    check_adrp(ctx, isec, r, p, t.wrapping_add_signed(a));
                    write_adrp(loc, t.wrapping_add_signed(a), p);
                }
                // ld-prime relaxes an ldr of either width, takes a GOT
                // load's 64-bit add as one relaxed already, and refuses
                // any other instruction.
                ARM64_RELOC_GOT_LOAD_PAGEOFF12 | ARM64_RELOC_TLVP_LOAD_PAGEOFF12 => {
                    let id = r.sym(file).unwrap();
                    if !ctx.symbols[id].can_relax_got(ctx) {
                        let g = ctx.symbols[id].got_addr(ctx);
                        if let Err(size) = write_add_ldst(loc, g.wrapping_add_signed(a)) {
                            report_ldst_alignment(ctx, isec, r, size);
                        }
                    } else {
                        let insn = read_ul32(loc);
                        let is_add = r.ty == ARM64_RELOC_GOT_LOAD_PAGEOFF12
                            && insn & 0xffc0_0000 == 0x9100_0000;
                        if is_ldr_imm(insn) || is_add {
                            let target = s.wrapping_add_signed(a);
                            let add =
                                0x9100_0000 | (insn & 0x3ff) | ((target as u32 & 0xfff) << 10);
                            write_ul32(loc, add);
                        } else {
                            isec.fixup_error(ctx, r.offset, format_args!("non-LDR instruction"));
                        }
                    }
                }
                ARM64_RELOC_POINTER_TO_GOT => {
                    let g = ctx.symbols[r.sym(file).unwrap()].got_addr(ctx);
                    write_ul32(loc, g.wrapping_add_signed(a).wrapping_sub(p) as u32);
                }
                _ => fatal!("unsupported relocation type: {}", r.ty),
            }
            i += 1;
        }
    }
}
