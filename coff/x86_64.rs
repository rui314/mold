//! AMD64 COFF relocations and import thunks.

use mold_common::endian::*;

use crate::arch::{Address, Target};
use crate::coff::*;
use crate::context::Context;

#[derive(Clone, Copy)]
pub struct X86_64;

impl Target for X86_64 {
    const MACHINE: u16 = IMAGE_FILE_MACHINE_AMD64;
    const SECTION_RELOCATION: u16 = IMAGE_REL_AMD64_SECTION;
    const IMPORT_THUNK_SIZE: u32 = 6;
    const PADDING: u8 = 0xcc;

    fn write_import_thunk(buf: &mut [u8], thunk_rva: u32, iat_rva: u32) {
        // jmp *disp32(%rip)
        buf[..2].copy_from_slice(&[0xff, 0x25]);
        write_ul32(&mut buf[2..], iat_rva.wrapping_sub(thunk_rva + 6));
    }

    fn base_reloc(ty: u16) -> Option<u16> {
        match ty {
            IMAGE_REL_AMD64_ADDR64 => Some(IMAGE_REL_BASED_DIR64),
            IMAGE_REL_AMD64_ADDR32 => Some(IMAGE_REL_BASED_HIGHLOW),
            _ => None,
        }
    }

    #[inline]
    fn relocate(
        ctx: &Context<Self>,
        buf: &mut [u8],
        ty: u16,
        target: Address,
        place: Address,
    ) -> Result<(), &'static str> {
        let size = match ty {
            IMAGE_REL_AMD64_ABSOLUTE => return Ok(()),
            IMAGE_REL_AMD64_ADDR64 => 8,
            IMAGE_REL_AMD64_SECTION => 2,
            IMAGE_REL_AMD64_SECREL7 => 1,
            IMAGE_REL_AMD64_ADDR32..=IMAGE_REL_AMD64_REL32_5 | IMAGE_REL_AMD64_SECREL => 4,
            _ => return Err("unsupported AMD64 relocation"),
        };
        if buf.len() < size {
            return Err("relocation extends past end of section");
        }
        // Absolute symbols already hold a VA. Subtract the image base
        // for ADDR32NB and for comparison with the instruction's RVA.
        let image_base = ctx.image_base;
        let base = if target.section == 0 { 0 } else { image_base };
        let va = base.wrapping_add(u64::from(target.rva));
        let rva = va.wrapping_sub(image_base) as i64;
        match ty {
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
