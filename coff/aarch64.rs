//! ARM64 COFF relocations and import thunks.

use mold_common::endian::*;
use mold_common::fatal;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::coff::*;
use crate::context::Context;

#[derive(Clone, Copy)]
pub struct AArch64;

impl Target for AArch64 {
    const MACHINE: u16 = IMAGE_FILE_MACHINE_ARM64;
    const SECTION_RELOCATION: u16 = IMAGE_REL_ARM64_SECTION;
    const EMULATIONS: &'static [&'static str] = &["aarch64pe", "arm64pe"];
    const ADDR32NB_RELOCATION: u16 = IMAGE_REL_ARM64_ADDR32NB;
    const IMPORT_THUNK_SIZE: u32 = 12;
    const DELAY_THUNK_SIZE: u32 = 12;
    const DELAY_STUB_SIZE: u32 = (STUB.len() * 4) as u32;
    // An empty UNWIND_INFO. The stub's frame is not unwound through, and
    // MinGW does not produce delay-loaded imports.
    const DELAY_UNWIND: &'static [u8] = &[1, 0, 0, 0];
    const RUNTIME_FUNCTION_SIZE: usize = 12;
    const PADDING: u8 = 0;

    fn write_import_thunk(buf: &mut [u8], thunk_rva: u32, iat_rva: u32) {
        // adrp x16, iat page; add x16, x16, #lo12; br x16
        write_ul32(&mut buf[0..], adrp_word(16, page_imm21(thunk_rva, iat_rva)));
        write_ul32(&mut buf[4..], add_word(16, 16, iat_rva));
        write_ul32(&mut buf[8..], 0xd61f_0200);
    }

    fn write_delay_thunk(buf: &mut [u8], rva: u32, slot: u32, tail: u32) {
        // The per-function thunk puts &IAT[i] in x17 and jumps to the
        // per-DLL tail thunk.
        write_ul32(&mut buf[0..], adrp_word(17, page_imm21(rva, slot)));
        write_ul32(&mut buf[4..], add_word(17, 17, slot));
        write_ul32(&mut buf[8..], branch_word(rva + 8, tail));
    }

    fn write_delay_tail(buf: &mut [u8], rva: u32, desc: u32, stub: u32) {
        // The per-DLL thunk puts the descriptor in x16.
        write_ul32(&mut buf[0..], adrp_word(16, page_imm21(rva, desc)));
        write_ul32(&mut buf[4..], add_word(16, 16, desc));
        write_ul32(&mut buf[8..], branch_word(rva + 8, stub));
    }

    fn write_delay_stub(buf: &mut [u8], rva: u32, helper: u32) {
        // x16 holds the descriptor and x17 the IAT slot address. The
        // stub saves the argument registers, calls the helper with
        // them in x0 and x1, and jumps to the returned address in x0.
        let mut words = STUB;
        words[13] = adrp_word(9, page_imm21(rva + 13 * 4, helper));
        words[14] = add_word(9, 9, helper);
        for (i, word) in words.iter().enumerate() {
            write_ul32(&mut buf[i * 4..], *word);
        }
        buf[words.len() * 4..].fill(Self::PADDING);
    }

    fn write_delay_pdata(buf: &mut [u8], start: u32, unwind: u32) {
        write_ul32(buf, start);
        write_ul32(&mut buf[4..], start + Self::DELAY_STUB_SIZE);
        write_ul32(&mut buf[8..], unwind);
    }

    // The unwinder binary-searches RUNTIME_FUNCTION records by BeginAddress.
    fn sort_pdata(buf: &mut [u8]) {
        let (entries, tail) = buf.as_chunks_mut::<{ Self::RUNTIME_FUNCTION_SIZE }>();
        if !tail.is_empty() {
            fatal!("invalid .pdata size: {}", buf.len());
        }
        entries.par_sort_by_key(|entry| read_ul32(entry));
    }

    fn base_reloc(ty: u16) -> Option<u16> {
        match ty {
            IMAGE_REL_ARM64_ADDR64 => Some(IMAGE_REL_BASED_DIR64),
            IMAGE_REL_ARM64_ADDR32 => Some(IMAGE_REL_BASED_HIGHLOW),
            _ => None,
        }
    }

    #[inline]
    fn relocation_field(buf: &mut [u8], ty: u16) -> Result<&mut [u8], &'static str> {
        let size = match ty {
            IMAGE_REL_ARM64_ABSOLUTE => 0,
            IMAGE_REL_ARM64_ADDR64 => 8,
            IMAGE_REL_ARM64_SECTION => 2,
            IMAGE_REL_ARM64_ADDR32
            | IMAGE_REL_ARM64_ADDR32NB
            | IMAGE_REL_ARM64_BRANCH26
            | IMAGE_REL_ARM64_PAGEBASE_REL21
            | IMAGE_REL_ARM64_REL21
            | IMAGE_REL_ARM64_PAGEOFFSET_12A
            | IMAGE_REL_ARM64_PAGEOFFSET_12L
            | IMAGE_REL_ARM64_SECREL
            | IMAGE_REL_ARM64_BRANCH19
            | IMAGE_REL_ARM64_BRANCH14
            | IMAGE_REL_ARM64_REL32 => 4,
            _ => return Err("unsupported ARM64 relocation"),
        };
        buf.get_mut(..size).ok_or("relocation extends past end of section")
    }

    #[inline]
    fn relocate(
        ctx: &Context<Self>,
        buf: &mut [u8],
        ty: u16,
        target: Address,
        place: Address,
    ) -> Result<(), &'static str> {
        let buf = Self::relocation_field(buf, ty)?;
        // Absolute symbols already hold a VA. Subtract the image base
        // for ADDR32NB and for comparison with the instruction's RVA.
        let image_base = ctx.image_base;
        let base = if target.section == 0 { 0 } else { image_base };
        let va = base.wrapping_add(u64::from(target.rva));
        let rva = va.wrapping_sub(image_base) as i64;
        let place_va = image_base.wrapping_add(u64::from(place.rva));
        match ty {
            IMAGE_REL_ARM64_ABSOLUTE => (),
            IMAGE_REL_ARM64_ADDR64 => write_ul64(buf, va.wrapping_add(read_ul64(buf))),
            IMAGE_REL_ARM64_ADDR32 => {
                let v = i128::from(va) + i128::from(read_il32(buf));
                write_ul32(buf, u32::try_from(v).map_err(|_| "ADDR32 relocation out of range")?);
            }
            IMAGE_REL_ARM64_ADDR32NB => write_ul32(buf, (rva as u32).wrapping_add(read_ul32(buf))),
            IMAGE_REL_ARM64_REL32 => {
                let v = i128::from(va) - i128::from(place_va) + i128::from(read_il32(buf));
                write_il32(buf, i32::try_from(v).map_err(|_| "REL32 relocation out of range")?);
            }
            IMAGE_REL_ARM64_SECTION => {
                // The DBI section map ends with a synthetic segment for
                // absolute symbols, immediately after the PE sections.
                let index = if !target.has_section() {
                    u16::try_from(ctx.output_sections.len() + 1)
                        .map_err(|_| "absolute section index out of range")?
                } else {
                    target.section
                };
                write_ul16(buf, index.wrapping_add(read_ul16(buf)));
            }
            IMAGE_REL_ARM64_SECREL if !target.has_section() => {
                // CodeView uses SECTION and SECREL pairs for all symbols.
                // Keep the addend for an absolute symbol.
                if place.section != 0 {
                    return Err("SECREL relocation cannot refer to an absolute symbol");
                }
            }
            IMAGE_REL_ARM64_SECREL => write_ul32(buf, target.offset.wrapping_add(read_ul32(buf))),
            // The addend is the sign-extended immediate already in the
            // instruction, as for the other instruction relocations.
            IMAGE_REL_ARM64_PAGEBASE_REL21 => {
                let instr = read_ul32(buf);
                let v = (i128::from(va) + i128::from(imm21_addend(instr))
                    - (i128::from(place_va) & !0xfff))
                    >> 12;
                if !(-(1i128 << 20)..(1i128 << 20)).contains(&v) {
                    return Err("PAGEBASE_REL21 relocation out of range");
                }
                write_ul32(buf, set_imm21(instr, v as u32));
            }
            IMAGE_REL_ARM64_REL21 => {
                let instr = read_ul32(buf);
                let v = i128::from(va) + i128::from(imm21_addend(instr)) - i128::from(place_va);
                if !(-(1i128 << 20)..(1i128 << 20)).contains(&v) {
                    return Err("REL21 relocation out of range");
                }
                write_ul32(buf, set_imm21(instr, v as u32));
            }
            IMAGE_REL_ARM64_PAGEOFFSET_12A => {
                let instr = read_ul32(buf);
                let v = va.wrapping_add(u64::from(read_imm12(instr))) & 0xfff;
                write_ul32(buf, set_imm12(instr, v as u32));
            }
            IMAGE_REL_ARM64_PAGEOFFSET_12L => {
                let instr = read_ul32(buf);
                let scale = page_offset_scale(instr);
                let a = u64::from(read_imm12(instr)) << scale;
                let v = (va.wrapping_add(a) & 0xfff) >> scale;
                write_ul32(buf, set_imm12(instr, v as u32));
            }
            IMAGE_REL_ARM64_BRANCH26 => {
                let instr = read_ul32(buf);
                let diff = i128::from(va) + i128::from(sign_extend(instr & 0x3ff_ffff, 26) << 2)
                    - i128::from(place_va);
                let v = branch_imm(diff, 26).ok_or("BRANCH26 relocation out of range")?;
                write_ul32(buf, instr & !0x3ff_ffff | v);
            }
            IMAGE_REL_ARM64_BRANCH19 => {
                let instr = read_ul32(buf);
                let diff = i128::from(va)
                    + i128::from(sign_extend((instr >> 5) & 0x7_ffff, 19) << 2)
                    - i128::from(place_va);
                let v = branch_imm(diff, 19).ok_or("BRANCH19 relocation out of range")?;
                write_ul32(buf, instr & !(0x7_ffff << 5) | v << 5);
            }
            IMAGE_REL_ARM64_BRANCH14 => {
                let instr = read_ul32(buf);
                let diff = i128::from(va) + i128::from(sign_extend((instr >> 5) & 0x3fff, 14) << 2)
                    - i128::from(place_va);
                let v = branch_imm(diff, 14).ok_or("BRANCH14 relocation out of range")?;
                write_ul32(buf, instr & !(0x3fff << 5) | v << 5);
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

fn imm21(instr: u32) -> u32 {
    ((instr >> 5) & 0x7_ffff) << 2 | (instr >> 29) & 3
}

fn imm21_addend(instr: u32) -> i64 {
    sign_extend(imm21(instr), 21)
}

fn set_imm21(instr: u32, imm: u32) -> u32 {
    instr & !(0x6000_0000 | 0x00ff_ffe0) | (imm & 3) << 29 | ((imm >> 2) & 0x7_ffff) << 5
}

fn read_imm12(instr: u32) -> u32 {
    (instr >> 10) & 0xfff
}

fn set_imm12(instr: u32, imm: u32) -> u32 {
    instr & !(0xfff << 10) | (imm & 0xfff) << 10
}

fn sign_extend(value: u32, bits: u32) -> i64 {
    let shift = 32 - bits;
    i64::from((value << shift) as i32 >> shift)
}

// The access size of an unsigned-offset load or store is in the size
// field, except for 128-bit SIMD&FP accesses, which encode size 0 with
// opc 3 (bits 23:22) and need a scale of 4.
fn page_offset_scale(instr: u32) -> u32 {
    if instr & (1 << 26) != 0 && (instr >> 22) & 3 == 3 { 4 } else { instr >> 30 }
}

fn branch_imm(diff: i128, bits: u32) -> Option<u32> {
    if diff % 4 != 0 {
        return None;
    }
    let v = diff >> 2;
    let limit = 1i128 << (bits - 1);
    if v < -limit || v >= limit {
        return None;
    }
    Some(v as u32 & ((1u32 << bits) - 1))
}

fn adrp_word(reg: u32, imm21: u32) -> u32 {
    0x9000_0000 | (imm21 & 3) << 29 | ((imm21 >> 2) & 0x7_ffff) << 5 | reg
}

fn add_word(rd: u32, rn: u32, imm12: u32) -> u32 {
    0x9100_0000 | (imm12 & 0xfff) << 10 | rn << 5 | rd
}

fn page_imm21(from_rva: u32, to_rva: u32) -> u32 {
    let diff = (i64::from(to_rva & !0xfff) - i64::from(from_rva & !0xfff)) >> 12;
    if !(-(1i64 << 20)..(1i64 << 20)).contains(&diff) {
        fatal!("PC-relative thunk out of range");
    }
    diff as u32 & 0x1f_ffff
}

fn branch_word(from_rva: u32, to_rva: u32) -> u32 {
    let diff = i128::from(i64::from(to_rva) - i64::from(from_rva));
    match branch_imm(diff, 26) {
        Some(imm) => 0x1400_0000 | imm,
        None => fatal!("PC-relative thunk out of range"),
    }
}

// Save x0-x8, x30 and q0-q7, call the helper in x9, restore all but the
// returned address in x0, and jump to it. Words 13 and 14 (adrp/add x9)
// are patched with the helper address by write_delay_stub.
#[rustfmt::skip]
const STUB: [u32; 28] = [
    0xd10343ff, // sub sp, sp, #208
    0xa90007e0, // stp x0, x1, [sp]
    0xa9010fe2, // stp x2, x3, [sp, #16]
    0xa90217e4, // stp x4, x5, [sp, #32]
    0xa9031fe6, // stp x6, x7, [sp, #48]
    0xf90023e8, // str x8, [sp, #64]
    0xf90027fe, // str x30, [sp, #72]
    0xad0287e0, // stp q0, q1, [sp, #80]
    0xad038fe2, // stp q2, q3, [sp, #112]
    0xad0497e4, // stp q4, q5, [sp, #144]
    0xad059fe6, // stp q6, q7, [sp, #176]
    0xaa1003e0, // mov x0, x16
    0xaa1103e1, // mov x1, x17
    0x90000009, // adrp x9, helper
    0x91000129, // add x9, x9, #:lo12:helper
    0xd63f0120, // blr x9
    0xa94007e0, // ldp x0, x1, [sp]
    0xa9410fe2, // ldp x2, x3, [sp, #16]
    0xa94217e4, // ldp x4, x5, [sp, #32]
    0xa9431fe6, // ldp x6, x7, [sp, #48]
    0xf94023e8, // ldr x8, [sp, #64]
    0xf94027fe, // ldr x30, [sp, #72]
    0xad4287e0, // ldp q0, q1, [sp, #80]
    0xad438fe2, // ldp q2, q3, [sp, #112]
    0xad4497e4, // ldp q4, q5, [sp, #144]
    0xad459fe6, // ldp q6, q7, [sp, #176]
    0x910343ff, // add sp, sp, #208
    0xd61f0000, // br x0
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_symbol() {
        let place = Address { rva: 0x1000, section: 1, offset: 0 };
        let mut ctx = Context::<AArch64>::new(Default::default());
        ctx.image_base = 0x10000000;
        let target = Address::absolute(0x12345678);
        let apply = |ty| {
            let mut buf = 4u64.to_le_bytes();
            AArch64::relocate(&ctx, &mut buf, ty, target, place).unwrap();
            read_ul64(&buf)
        };
        assert_eq!(apply(IMAGE_REL_ARM64_ADDR64), 0x1234567c);
        assert_eq!(apply(IMAGE_REL_ARM64_ADDR32), 0x1234567c);
        assert_eq!(apply(IMAGE_REL_ARM64_ADDR32NB), 0x0234567c);
        let mut buf = 4u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_REL32, target, place).unwrap();
        assert_eq!(read_ul32(&buf), 0x234467c);

        let mut buf = 0x9000_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_PAGEBASE_REL21, target, place).unwrap();
        assert_eq!(imm21(read_ul32(&buf)), 0x2344);
        let mut buf = 0x9100_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_PAGEOFFSET_12A, target, place).unwrap();
        assert_eq!(read_imm12(read_ul32(&buf)), 0x678);
        let mut buf = 0xf940_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_PAGEOFFSET_12L, target, place).unwrap();
        assert_eq!(read_imm12(read_ul32(&buf)), 0xcf);
        let mut buf = 0x9400_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_BRANCH26, target, place).unwrap();
        assert_eq!(read_ul32(&buf) & 0x3ff_ffff, 0x8d119e);

        ctx.image_base = 0x140000000;
        let mut buf = 0x9400_0000u32.to_le_bytes();
        assert!(
            AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_BRANCH26, target, place).is_err()
        );
    }

    #[test]
    fn relocations() {
        let target = Address { rva: 0x1123, section: 2, offset: 0x123 };
        let place = Address { rva: 0x2000, section: 1, offset: 0 };
        let ctx = Context::<AArch64>::new(Default::default());
        let apply = |ty, value: u64| {
            let mut buf = value.to_le_bytes();
            AArch64::relocate(&ctx, &mut buf, ty, target, place).unwrap();
            read_ul64(&buf)
        };
        assert_eq!(apply(IMAGE_REL_ARM64_ADDR64, 4), ctx.image_base + 0x1127);
        assert_eq!(apply(IMAGE_REL_ARM64_ADDR32NB, 4), 0x1127);
        assert_eq!(apply(IMAGE_REL_ARM64_SECTION, 1), 3);
        assert_eq!(apply(IMAGE_REL_ARM64_SECREL, 3), 0x126);

        let mut buf = 0x9000_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_PAGEBASE_REL21, target, place).unwrap();
        assert_eq!(imm21(read_ul32(&buf)), 0x1fffff);
        let mut buf = 0x9100_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_PAGEOFFSET_12A, target, place).unwrap();
        assert_eq!(read_imm12(read_ul32(&buf)), 0x123);

        let branch_target = Address { rva: 0x1124, ..target };
        let mut buf = 0x9400_0000u32.to_le_bytes();
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_BRANCH26, branch_target, place).unwrap();
        assert_eq!(read_ul32(&buf) & 0x3ff_ffff, 0x3fffc49);

        let mut buf = [0; 8];
        assert!(AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_ADDR32, target, place).is_err());
        assert!(
            AArch64::relocate(&ctx, &mut buf[..7], IMAGE_REL_ARM64_ADDR64, target, place).is_err()
        );
    }

    #[test]
    fn absolute_segment() {
        use crate::chunks::output_section::OutputSection;

        let mut ctx = Context::<AArch64>::new(Default::default());
        for name in [b".text".as_slice(), b".data", b".reloc"] {
            ctx.output_sections.push(OutputSection::new(name));
        }
        let mut buf = 7u32.to_le_bytes();
        let target = Address::absolute(0x1234);
        let ty = IMAGE_REL_ARM64_SECREL;
        let codeview = Address::default();
        let text = Address { rva: 0x1000, section: 1, offset: 0 };
        AArch64::relocate(&ctx, &mut buf, ty, target, codeview).unwrap();
        assert_eq!(read_ul32(&buf), 7);
        assert!(AArch64::relocate(&ctx, &mut buf, ty, target, text).is_err());
        let mut buf = [0; 2];
        AArch64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_SECTION, target, codeview).unwrap();
        assert_eq!(read_ul16(&buf), 4);
    }

    #[test]
    fn thunks() {
        let mut buf = [0; 12];
        AArch64::write_import_thunk(&mut buf, 0x1000, 0x1123);
        let words: Vec<u32> = buf.as_chunks::<4>().0.iter().map(|w| read_ul32(w)).collect();
        assert_eq!(words, [0x9000_0010, 0x9104_8e10, 0xd61f_0200]);

        let mut buf = [0; 12];
        AArch64::write_delay_thunk(&mut buf, 0x1000, 0x1123, 0x3000);
        let words: Vec<u32> = buf.as_chunks::<4>().0.iter().map(|w| read_ul32(w)).collect();
        assert_eq!(words, [0x9000_0011, 0x9104_8e31, 0x1400_07fe]);
    }
}
