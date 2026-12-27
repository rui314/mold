//! ARM64 COFF relocations and import thunks.

use mold_common::bits::{is_int, sign_extend};
use mold_common::endian::*;
use mold_common::{fatal, warn};

use crate::arch::{self, Address, Target};
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::thunks;

#[derive(Clone, Copy)]
pub struct Arm64;

impl Target for Arm64 {
    const MACHINE: u16 = IMAGE_FILE_MACHINE_ARM64;
    const WORD_SIZE: u32 = 8;
    const CODEVIEW_CPU: u16 = 0xf6; // CV_CFL_ARM64
    const ADDR32NB_RELOCATION: u16 = IMAGE_REL_ARM64_ADDR32NB;
    const SECTION_RELOCATION: u16 = IMAGE_REL_ARM64_SECTION;
    const IMPORT_THUNK_SIZE: u32 = 12;
    const DELAY_THUNK_SIZE: u32 = 16;
    const DELAY_STUB_SIZE: u32 = size_of_val(STUB) as u32;
    const DELAY_UNWIND: &'static [u8] = &[]; // Packed into .pdata.
    const RUNTIME_FUNCTION_SIZE: usize = 8;
    const PADDING: u8 = 0; // udf #0
    const BRANCH_RANGE: u32 = 1 << 27;
    const THUNK_SIZE: u32 = 12;

    fn branch_addend(ty: u16, data: &[u8], offset: u32) -> Option<i32> {
        if ty != IMAGE_REL_ARM64_BRANCH26 {
            return None;
        }
        let insn = data.get(offset as usize..)?.get(..4)?;
        Some((sign_extend(u64::from(read_ul32(insn)), 26) << 2) as i32)
    }

    fn write_thunk(buf: &mut [u8], rva: u32, target: u32) {
        write_adrp_add(buf, rva, 16, target);
        write_ul32(&mut buf[8..], 0xd61f_0200); // br x16
    }

    fn check_options(args: &mut Args) {
        // Windows requires ASLR for ARM64 images.
        if !args.dynamic_base {
            let opt = if args.fixed { "/fixed" } else { "/dynamicbase:no" };
            fatal!("{opt} is not compatible with ARM64");
        }
        if args.image_base.is_some_and(|base| base < 1 << 32) {
            fatal!("/base must be at least 4 GiB for ARM64");
        }
        if args.large_address_aware == Some(false) {
            warn!("ignoring /largeaddressaware:no for ARM64");
            args.large_address_aware = Some(true);
        }
    }

    fn write_import_thunk(_ctx: &Context<Self>, buf: &mut [u8], thunk_rva: u32, iat_rva: u32) {
        // adrp x16, slot
        // ldr  x16, [x16, :lo12:slot]
        // br   x16
        write_ul32(buf, adrp(16, thunk_rva, iat_rva));
        write_ul32(&mut buf[4..], 0xf940_0210 | ((iat_rva & 0xfff) >> 3) << 10);
        write_ul32(&mut buf[8..], 0xd61f_0200);
    }

    fn write_delay_thunk(_ctx: &Context<Self>, buf: &mut [u8], rva: u32, slot: u32, tail: u32) {
        write_leaf(buf, rva, 16, slot, tail);
    }

    fn write_delay_tail(_ctx: &Context<Self>, buf: &mut [u8], rva: u32, desc: u32, stub: u32) {
        write_leaf(buf, rva, 17, desc, stub);
    }

    fn write_delay_stub(buf: &mut [u8], rva: u32, helper: u32) {
        for (word, &insn) in buf.as_chunks_mut::<4>().0.iter_mut().zip(STUB) {
            write_ul32(word, insn);
        }
        buf[Self::DELAY_STUB_SIZE as usize..].fill(Self::PADDING);
        // The helper can be anywhere in .text. Its address fits in
        // an ADRP/ADD pair even if BL would be out of range.
        write_adrp_add(&mut buf[52..], rva + 52, 16, helper);
    }

    fn write_delay_pdata(buf: &mut [u8], start: u32, _unwind: u32) {
        // Packed unwind data. FunctionLength counts instructions and
        // starts at bit 2. CR=3 saves FP/LR in a 224-byte stack frame.
        write_ul32(buf, start);
        write_ul32(&mut buf[4..], 1 | Self::DELAY_STUB_SIZE | (3 << 21) | (14 << 23));
    }

    fn sort_pdata(buf: &mut [u8]) {
        arch::sort_pdata::<{ Self::RUNTIME_FUNCTION_SIZE }>(buf);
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
            IMAGE_REL_ARM64_ADDR32..=IMAGE_REL_ARM64_SECREL_LOW12L
            | IMAGE_REL_ARM64_BRANCH19..=IMAGE_REL_ARM64_REL32 => 4,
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
        let va = target.va(ctx.image_base);
        let rva = va.wrapping_sub(ctx.image_base) as i64;
        let pc = i64::from(place.rva);
        match ty {
            IMAGE_REL_ARM64_ABSOLUTE => (),
            IMAGE_REL_ARM64_ADDR64 => write_ul64(buf, va.wrapping_add(read_ul64(buf))),
            IMAGE_REL_ARM64_ADDR32 => arch::write_addr32(buf, va)?,
            IMAGE_REL_ARM64_ADDR32NB => write_ul32(buf, (rva as u32).wrapping_add(read_ul32(buf))),
            IMAGE_REL_ARM64_REL32 => arch::write_rel32(buf, rva, pc + 4)?,
            IMAGE_REL_ARM64_SECTION => arch::write_section(buf, target, ctx.output_sections.len())?,
            IMAGE_REL_ARM64_SECREL => {
                write_ul32(buf, target.section_offset(place)?.wrapping_add(read_ul32(buf)));
            }
            IMAGE_REL_ARM64_BRANCH26 => {
                let addend = sign_extend(u64::from(read_ul32(buf)), 26) << 2;
                let dest = rva.wrapping_add(addend);
                let mut disp = dest.wrapping_sub(pc);
                if !is_int(disp, 28)
                    && disp & 3 == 0
                    && let Some(thunk) = thunks::find(ctx, place, dest)
                {
                    disp = i64::from(thunk) - pc;
                }
                write_branch(buf, disp, 26, 0)?;
            }
            IMAGE_REL_ARM64_BRANCH19 => branch(buf, rva.wrapping_sub(pc), 19, 5)?,
            IMAGE_REL_ARM64_BRANCH14 => branch(buf, rva.wrapping_sub(pc), 14, 5)?,
            IMAGE_REL_ARM64_PAGEBASE_REL21 | IMAGE_REL_ARM64_REL21 => {
                // COFF stores a byte addend even in ADRP. Apply it before
                // rounding the target address down to a page boundary.
                let insn = read_ul32(buf);
                let addend = ((insn >> 29) & 3) | ((insn >> 5) & 0x7ffff) << 2;
                let addr = rva.wrapping_add(sign_extend(u64::from(addend), 21));
                let shift = if ty == IMAGE_REL_ARM64_PAGEBASE_REL21 { 12 } else { 0 };
                let delta = (addr >> shift).wrapping_sub(pc >> shift);
                if !is_int(delta, 21) {
                    return Err("ADR/ADRP relocation out of range");
                }
                write_ul32(buf, (insn & !0x60ff_ffe0) | imm21(delta as u32));
            }
            IMAGE_REL_ARM64_PAGEOFFSET_12A => page_offset(buf, va as u32, 0)?,
            IMAGE_REL_ARM64_PAGEOFFSET_12L => page_offset(buf, va as u32, scale(buf))?,
            IMAGE_REL_ARM64_SECREL_LOW12A => page_offset(buf, target.section_offset(place)?, 0)?,
            IMAGE_REL_ARM64_SECREL_LOW12L => {
                page_offset(buf, target.section_offset(place)?, scale(buf))?
            }
            IMAGE_REL_ARM64_SECREL_HIGH12A => {
                let insn = read_ul32(buf);
                let hi = (target.section_offset(place)? >> 12) + ((insn >> 10) & 0xfff);
                if hi > 0xfff {
                    return Err("SECREL_HIGH12A relocation out of range");
                }
                write_ul32(buf, (insn & !0x003f_fc00) | (hi << 10));
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

// ADR and ADRP split their immediate between immlo and immhi.
fn imm21(value: u32) -> u32 {
    ((value & 3) << 29) | ((value >> 2) & 0x7ffff) << 5
}

fn adrp(reg: u32, pc: u32, addr: u32) -> u32 {
    0x9000_0000 | imm21((addr >> 12).wrapping_sub(pc >> 12)) | reg
}

fn branch(buf: &mut [u8], delta: i64, bits: u32, shift: u32) -> Result<(), &'static str> {
    let addend = sign_extend(u64::from(read_ul32(buf) >> shift), bits) << 2;
    write_branch(buf, delta.wrapping_add(addend), bits, shift)
}

fn write_branch(buf: &mut [u8], disp: i64, bits: u32, shift: u32) -> Result<(), &'static str> {
    if disp & 3 != 0 {
        return Err("misaligned branch target");
    }
    if !is_int(disp, bits + 2) {
        return Err("branch relocation out of range");
    }
    let insn = read_ul32(buf);
    let mask = (1 << bits) - 1;
    write_ul32(buf, (insn & !(mask << shift)) | (((disp as u32 >> 2) & mask) << shift));
    Ok(())
}

// LDR/STR encode their unsigned offset in units of the access size.
// A 128-bit vector uses the same size bits as a byte.
fn scale(buf: &[u8]) -> u32 {
    let insn = read_ul32(buf);
    if insn & 0xc480_0000 == 0x0480_0000 { 4 } else { insn >> 30 }
}

fn page_offset(buf: &mut [u8], value: u32, scale: u32) -> Result<(), &'static str> {
    let insn = read_ul32(buf);
    if value & ((1 << scale) - 1) != 0 {
        return Err("misaligned load/store target");
    }
    let offset = ((value >> scale) + ((insn >> 10) & 0xfff)) & (0xfff >> scale);
    write_ul32(buf, (insn & !0x003f_fc00) | (offset << 10));
    Ok(())
}

fn write_adrp_add(buf: &mut [u8], rva: u32, reg: u32, addr: u32) {
    write_ul32(buf, adrp(reg, rva, addr));
    write_ul32(&mut buf[4..], 0x9100_0000 | ((addr & 0xfff) << 10) | (reg << 5) | reg);
}

// Use the two intra-procedure-call scratch registers for the slot
// and descriptor addresses. Align each indirect target to 16 bytes for CFG.
fn write_leaf(buf: &mut [u8], rva: u32, reg: u32, addr: u32, next: u32) {
    write_adrp_add(buf, rva, reg, addr);
    write_ul32(&mut buf[8..], 0x1400_0000); // b
    branch(&mut buf[8..], i64::from(next) - i64::from(rva + 8), 26, 0)
        .unwrap_or_else(|_| fatal!("delay-load thunk out of range"));
    write_ul32(&mut buf[12..], 0);
}

// Save all argument registers, including the indirect result pointer
// in x8. The helper returns the callee's address in x0.
#[rustfmt::skip]
const STUB: &[u32] = &[
    0xa9b2_7bfd, // stp x29, x30, [sp, #-224]!
    0x9100_03fd, // mov x29, sp
    0xa901_07e0, // stp x0, x1, [sp, #16]
    0xa902_0fe2, // stp x2, x3, [sp, #32]
    0xa903_17e4, // stp x4, x5, [sp, #48]
    0xa904_1fe6, // stp x6, x7, [sp, #64]
    0xf900_2be8, // str x8, [sp, #80]
    0xad03_07e0, // stp q0, q1, [sp, #96]
    0xad04_0fe2, // stp q2, q3, [sp, #128]
    0xad05_17e4, // stp q4, q5, [sp, #160]
    0xad06_1fe6, // stp q6, q7, [sp, #192]
    0xaa11_03e0, // mov x0, x17
    0xaa10_03e1, // mov x1, x16
    0x9000_0010, // adrp x16, __delayLoadHelper2
    0x9100_0210, // add x16, x16, :lo12:__delayLoadHelper2
    0xd63f_0200, // blr x16
    0xaa00_03f0, // mov x16, x0
    0xad46_1fe6, // ldp q6, q7, [sp, #192]
    0xad45_17e4, // ldp q4, q5, [sp, #160]
    0xad44_0fe2, // ldp q2, q3, [sp, #128]
    0xad43_07e0, // ldp q0, q1, [sp, #96]
    0xf940_2be8, // ldr x8, [sp, #80]
    0xa944_1fe6, // ldp x6, x7, [sp, #64]
    0xa943_17e4, // ldp x4, x5, [sp, #48]
    0xa942_0fe2, // ldp x2, x3, [sp, #32]
    0xa941_07e0, // ldp x0, x1, [sp, #16]
    0xa8ce_7bfd, // ldp x29, x30, [sp], #224
    0xd61f_0200, // br x16
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_addends() {
        let ctx = Context::<Arm64>::new(Default::default());
        let target = Address { section: 2, rva: 0x2ff0, offset: 0xff0 };
        let place = Address { section: 1, rva: 0x1000, offset: 0 };
        let apply = |ty, insn: u32| {
            let mut buf = insn.to_le_bytes();
            Arm64::relocate(&ctx, &mut buf, ty, target, place).unwrap();
            read_ul32(&buf)
        };
        // ADRP/ADD for symbol + 24 crosses the page boundary.
        assert_eq!(apply(IMAGE_REL_ARM64_PAGEBASE_REL21, 0x9000_00c4), 0xd000_0004);
        assert_eq!(apply(IMAGE_REL_ARM64_PAGEOFFSET_12A, 0x9100_6084), 0x9100_2084);
        // ADRP/LDR for symbol - 8. The 64-bit load counts doublewords.
        assert_eq!(apply(IMAGE_REL_ARM64_PAGEBASE_REL21, 0x90ff_ffc6), 0xb000_0006);
        assert_eq!(apply(IMAGE_REL_ARM64_PAGEOFFSET_12L, 0xf947_fcc6), 0xf947_f4c6);
        // LDR Q0 counts 16-byte units.
        assert_eq!(apply(IMAGE_REL_ARM64_PAGEOFFSET_12L, 0x3dc0_0000), 0x3dc3_fc00);
    }

    #[test]
    fn branch_ranges() {
        for (insn, bits, shift) in
            [(0x9400_0000u32, 26, 0), (0x5400_0001, 19, 5), (0x3608_0001, 14, 5)]
        {
            let apply = |delta| {
                let mut buf = insn.to_le_bytes();
                branch(&mut buf, delta, bits, shift).map(|_| read_ul32(&buf))
            };
            let limit = 1 << (bits + 1);
            assert_eq!(apply(-limit), Ok(insn | (1 << (bits - 1 + shift))));
            assert!(apply(limit - 4).is_ok());
            assert!(apply(-limit - 4).is_err());
            assert!(apply(limit).is_err());
            assert!(apply(2).is_err());
        }
    }

    #[test]
    fn branch_to_thunk() {
        use crate::chunks::output_section::OutputSection;

        let mut ctx = Context::<Arm64>::new(Default::default());
        let base = Address { section: 1, rva: 0x1000, offset: 0 };
        let range = Arm64::BRANCH_RANGE;
        let sym = base.plus(4);
        let target = sym.rva + 4;
        let mut text = OutputSection::new(b".text");
        text.hdr.virtual_address.set(base.rva);
        text.thunks = vec![
            thunks::Entry { target, offset: range + 32 },
            thunks::Entry { target, offset: 3 * range + 16 },
        ];
        ctx.output_sections.push(text);

        let apply = |off, insn: u32| {
            let mut buf = insn.to_le_bytes();
            Arm64::relocate(&ctx, &mut buf, IMAGE_REL_ARM64_BRANCH26, sym, base.plus(off))
                .map(|_| read_ul32(&buf))
        };
        // Branch directly to sym+4 at the negative limit. One word
        // farther away, use a thunk and don't add 4 to its address.
        assert_eq!(apply(range + 8, 0x1400_0001), Ok(0x1600_0000));
        assert_eq!(apply(range + 12, 0x9400_0001), Ok(0x9400_0005));
        // Only the second entry is in range, and neither is for sym.
        assert_eq!(apply(3 * range, 0x1400_0001), Ok(0x1400_0004));
        assert!(apply(3 * range, 0x1400_0000).is_err());
    }
}
