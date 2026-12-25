//! AMD64 COFF relocations and import thunks.

use mold_common::endian::*;
use mold_common::fatal;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::coff::*;
use crate::context::Context;

#[derive(Clone, Copy)]
pub struct X86_64;

impl Target for X86_64 {
    const MACHINE: u16 = IMAGE_FILE_MACHINE_AMD64;
    const SECTION_RELOCATION: u16 = IMAGE_REL_AMD64_SECTION;
    const EMULATIONS: &'static [&'static str] = &["i386pep"];
    const ADDR32NB_RELOCATION: u16 = IMAGE_REL_AMD64_ADDR32NB;
    const IMPORT_THUNK_SIZE: u32 = 6;
    const DELAY_THUNK_SIZE: u32 = 16;
    const DELAY_STUB_SIZE: u32 = STUB.len() as u32;
    // UNWIND_INFO version 1, prologue of seven bytes, UWOP_ALLOC_LARGE(168).
    const DELAY_UNWIND: &'static [u8] = &[1, 7, 2, 0, 7, 1, 21, 0];
    const RUNTIME_FUNCTION_SIZE: usize = 12;
    const PADDING: u8 = 0xcc;

    fn write_import_thunk(buf: &mut [u8], thunk_rva: u32, iat_rva: u32) {
        // jmp *disp32(%rip)
        buf[..2].copy_from_slice(&[0xff, 0x25]);
        write_ul32(&mut buf[2..], iat_rva.wrapping_sub(thunk_rva + 6));
    }

    fn write_delay_thunk(buf: &mut [u8], rva: u32, slot: u32, tail: u32) {
        // The per-function thunk puts &IAT[i] in r11.
        write_leaf(buf, rva, 0x1d, slot, tail);
    }

    fn write_delay_tail(buf: &mut [u8], rva: u32, desc: u32, stub: u32) {
        // The per-DLL thunk puts the descriptor in r10.
        write_leaf(buf, rva, 0x15, desc, stub);
    }

    fn write_delay_stub(buf: &mut [u8], rva: u32, helper: u32) {
        buf[..STUB.len()].copy_from_slice(STUB);
        buf[STUB.len()..].fill(Self::PADDING);
        // The displacement in the call to __delayLoadHelper2 starts at byte 70.
        rel32(buf, 70, rva, helper);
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
            IMAGE_REL_AMD64_ADDR64 => Some(IMAGE_REL_BASED_DIR64),
            IMAGE_REL_AMD64_ADDR32 => Some(IMAGE_REL_BASED_HIGHLOW),
            _ => None,
        }
    }

    #[inline]
    fn relocation_field(buf: &mut [u8], ty: u16) -> Result<&mut [u8], &'static str> {
        let size = match ty {
            IMAGE_REL_AMD64_ABSOLUTE => 0,
            IMAGE_REL_AMD64_ADDR64 => 8,
            IMAGE_REL_AMD64_SECTION => 2,
            IMAGE_REL_AMD64_SECREL7 => 1,
            IMAGE_REL_AMD64_ADDR32..=IMAGE_REL_AMD64_REL32_5 | IMAGE_REL_AMD64_SECREL => 4,
            _ => return Err("unsupported AMD64 relocation"),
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
        match ty {
            IMAGE_REL_AMD64_ABSOLUTE => (),
            IMAGE_REL_AMD64_ADDR64 => write_ul64(buf, va.wrapping_add(read_ul64(buf))),
            IMAGE_REL_AMD64_ADDR32 => {
                let v = i128::from(va) + i128::from(read_il32(buf));
                write_ul32(buf, u32::try_from(v).map_err(|_| "ADDR32 relocation out of range")?);
            }
            IMAGE_REL_AMD64_ADDR32NB => write_ul32(buf, (rva as u32).wrapping_add(read_ul32(buf))),
            IMAGE_REL_AMD64_REL32..=IMAGE_REL_AMD64_REL32_5 => {
                // The displacement is relative to the end of the instruction.
                // Up to five bytes of immediate operands may follow it.
                let end = i64::from(place.rva) + 4 + i64::from(ty - IMAGE_REL_AMD64_REL32);
                let v = rva.wrapping_sub(end).wrapping_add(i64::from(read_il32(buf)));
                write_il32(buf, i32::try_from(v).map_err(|_| "REL32 relocation out of range")?);
            }
            IMAGE_REL_AMD64_SECTION => {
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
            IMAGE_REL_AMD64_SECREL | IMAGE_REL_AMD64_SECREL7 if !target.has_section() => {
                // CodeView uses SECTION and SECREL pairs for all symbols.
                // Keep the addend for an absolute symbol.
                if place.section != 0 {
                    return Err("SECREL relocation cannot refer to an absolute symbol");
                }
            }
            IMAGE_REL_AMD64_SECREL => write_ul32(buf, target.offset.wrapping_add(read_ul32(buf))),
            IMAGE_REL_AMD64_SECREL7 => {
                let v = target.offset.wrapping_add(u32::from(buf[0] & 127));
                if v >= 128 {
                    return Err("SECREL7 relocation out of range");
                }
                buf[0] = buf[0] & 128 | v as u8;
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

fn rel32(buf: &mut [u8], off: u32, rva: u32, target: u32) {
    let disp = i64::from(target) - i64::from(rva + off + 4);
    let disp = i32::try_from(disp).unwrap_or_else(|_| fatal!("delay-load thunk out of range"));
    write_il32(&mut buf[off as usize..], disp);
}

// R10 and R11 are volatile on Windows x64 and carry no arguments.
// Both resolver thunks use the same two instructions. The ModR/M
// byte selects R10 (0x15) or R11 (0x1d) as the destination of LEA.
fn write_leaf(buf: &mut [u8], rva: u32, modrm: u8, addr: u32, next: u32) {
    // lea r10/r11, [rip + disp32]
    // jmp rel32
    buf[..3].copy_from_slice(&[0x4c, 0x8d, modrm]);
    rel32(buf, 3, rva, addr);
    buf[7] = 0xe9;
    rel32(buf, 8, rva, next);
    buf[12..X86_64::DELAY_THUNK_SIZE as usize].fill(X86_64::PADDING);
}

// All DLLs can use the same stub and the same RUNTIME_FUNCTION record.
// Save integer and vector arguments (including xmm4 and xmm5 for
// __vectorcall), reserve 32 bytes of shadow space and align the stack
// for the call to __delayLoadHelper2. It returns the callee in rax.
#[rustfmt::skip]
const STUB: &[u8] = &[
    0x48, 0x81, 0xec, 0xa8, 0, 0, 0,   // sub rsp, 168
    0x48, 0x89, 0x4c, 0x24, 0x20,       // mov [rsp+32], rcx
    0x48, 0x89, 0x54, 0x24, 0x28,       // mov [rsp+40], rdx
    0x4c, 0x89, 0x44, 0x24, 0x30,       // mov [rsp+48], r8
    0x4c, 0x89, 0x4c, 0x24, 0x38,       // mov [rsp+56], r9
    0x0f, 0x29, 0x44, 0x24, 0x40,       // movaps [rsp+64], xmm0
    0x0f, 0x29, 0x4c, 0x24, 0x50,       // movaps [rsp+80], xmm1
    0x0f, 0x29, 0x54, 0x24, 0x60,       // movaps [rsp+96], xmm2
    0x0f, 0x29, 0x5c, 0x24, 0x70,       // movaps [rsp+112], xmm3
    0x0f, 0x29, 0xa4, 0x24, 0x80, 0, 0, 0, // movaps [rsp+128], xmm4
    0x0f, 0x29, 0xac, 0x24, 0x90, 0, 0, 0, // movaps [rsp+144], xmm5
    0x4c, 0x89, 0xd1,                   // mov rcx, r10
    0x4c, 0x89, 0xda,                   // mov rdx, r11
    0xe8, 0, 0, 0, 0,                   // call __delayLoadHelper2
    0x0f, 0x28, 0xac, 0x24, 0x90, 0, 0, 0, // movaps xmm5, [rsp+144]
    0x0f, 0x28, 0xa4, 0x24, 0x80, 0, 0, 0, // movaps xmm4, [rsp+128]
    0x0f, 0x28, 0x5c, 0x24, 0x70,       // movaps xmm3, [rsp+112]
    0x0f, 0x28, 0x54, 0x24, 0x60,       // movaps xmm2, [rsp+96]
    0x0f, 0x28, 0x4c, 0x24, 0x50,       // movaps xmm1, [rsp+80]
    0x0f, 0x28, 0x44, 0x24, 0x40,       // movaps xmm0, [rsp+64]
    0x4c, 0x8b, 0x4c, 0x24, 0x38,       // mov r9, [rsp+56]
    0x4c, 0x8b, 0x44, 0x24, 0x30,       // mov r8, [rsp+48]
    0x48, 0x8b, 0x54, 0x24, 0x28,       // mov rdx, [rsp+40]
    0x48, 0x8b, 0x4c, 0x24, 0x20,       // mov rcx, [rsp+32]
    0x48, 0x81, 0xc4, 0xa8, 0, 0, 0,   // add rsp, 168
    0x48, 0xff, 0xe0,                   // jmp rax
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_symbol() {
        let place = Address { rva: 0x1000, section: 1, offset: 0 };
        let mut ctx = Context::<X86_64>::new(Default::default());
        ctx.image_base = 0x10000000;
        let target = Address::absolute(0x12345678);
        let apply = |ty| {
            let mut buf = 4u64.to_le_bytes();
            X86_64::relocate(&ctx, &mut buf, ty, target, place).unwrap();
            read_ul64(&buf)
        };
        assert_eq!(apply(IMAGE_REL_AMD64_ADDR64), 0x1234567c);
        assert_eq!(apply(IMAGE_REL_AMD64_ADDR32), 0x1234567c);
        assert_eq!(apply(IMAGE_REL_AMD64_ADDR32NB), 0x0234567c);
        for i in 0..=5 {
            assert_eq!(apply(IMAGE_REL_AMD64_REL32 + i), 0x02344678 - u64::from(i));
        }
        let mut buf = [0; 4];
        let rel = IMAGE_REL_AMD64_REL32;
        X86_64::relocate(&ctx, &mut buf, rel, Address::absolute(0), place).unwrap();
        assert_eq!(read_il32(&buf), -0x10001004);
        ctx.image_base = 0x140000000;
        assert!(X86_64::relocate(&ctx, &mut buf, rel, target, place).is_err());
    }

    #[test]
    fn absolute_segment() {
        use crate::chunks::output_section::OutputSection;

        let mut ctx = Context::<X86_64>::new(Default::default());
        for name in [b".text".as_slice(), b".data", b".reloc"] {
            ctx.output_sections.push(OutputSection::new(name));
        }
        let mut buf = 7u32.to_le_bytes();
        let target = Address::absolute(0x1234);
        let ty = IMAGE_REL_AMD64_SECREL;
        let codeview = Address::default();
        let text = Address { rva: 0x1000, section: 1, offset: 0 };
        X86_64::relocate(&ctx, &mut buf, ty, target, codeview).unwrap();
        assert_eq!(read_ul32(&buf), 7);
        assert!(X86_64::relocate(&ctx, &mut buf, ty, target, text).is_err());
        let mut buf = [0; 2];
        X86_64::relocate(&ctx, &mut buf, IMAGE_REL_AMD64_SECTION, target, codeview).unwrap();
        assert_eq!(read_ul16(&buf), 4);
    }

    #[test]
    fn relocations() {
        let target = Address { rva: 0x1123, section: 2, offset: 0x123 };
        let place = Address { rva: 0x2000, section: 1, offset: 0 };
        let ctx = Context::<X86_64>::new(Default::default());
        let apply = |ty, value: u64| {
            let mut buf = value.to_le_bytes();
            X86_64::relocate(&ctx, &mut buf, ty, target, place).unwrap();
            read_ul64(&buf)
        };
        assert_eq!(apply(IMAGE_REL_AMD64_ADDR64, 4), ctx.image_base + 0x1127);
        assert_eq!(apply(IMAGE_REL_AMD64_ADDR32NB, 4), 0x1127);
        assert_eq!(apply(IMAGE_REL_AMD64_SECTION, 1), 3);
        assert_eq!(apply(IMAGE_REL_AMD64_SECREL, 3), 0x126);
        for i in 0..=5 {
            let val = apply(IMAGE_REL_AMD64_REL32 + i, 2);
            assert_eq!(val as i32, 0x1123 + 2 - 0x2004 - i32::from(i));
        }
        let mut buf = [0; 8];
        assert!(X86_64::relocate(&ctx, &mut buf, IMAGE_REL_AMD64_ADDR32, target, place).is_err());
        assert!(
            X86_64::relocate(&ctx, &mut buf[..7], IMAGE_REL_AMD64_ADDR64, target, place).is_err()
        );
    }
}
