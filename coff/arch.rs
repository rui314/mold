//! Architecture-specific operations used by the COFF linker.

use mold_common::endian::*;
use mold_common::fatal;
use rayon::prelude::*;

pub use crate::arm64::Arm64;
use crate::cmdline::Args;
use crate::context::Context;
pub use crate::i386::I386;
pub use crate::x86_64::X86_64;

/// A resolved address. Section indices are one-based. An absolute
/// symbol has section zero and its value in rva.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Address {
    pub rva: u32,
    pub section: u16,
    pub offset: u32,
}

impl Address {
    pub fn absolute(value: u32) -> Self {
        Self { rva: value, section: 0, offset: value }
    }

    // Absolute symbols and __ImageBase both lie outside the output
    // sections. Only the latter moves when the loader rebases the image.
    pub fn has_section(self) -> bool {
        !matches!(self.section, 0 | u16::MAX)
    }

    // An absolute symbol already holds a VA.
    pub fn va(self, image_base: u64) -> u64 {
        let base = if self.section == 0 { 0 } else { image_base };
        base.wrapping_add(u64::from(self.rva))
    }

    pub fn plus(self, n: u32) -> Self {
        Self { rva: self.rva.wrapping_add(n), offset: self.offset.wrapping_add(n), ..self }
    }

    pub fn section_offset(self, place: Address) -> Result<u32, &'static str> {
        if self.has_section() {
            return Ok(self.offset);
        }
        // CodeView uses SECTION and SECREL pairs for all symbols.
        // Keep the addend for an absolute symbol.
        if place.section == 0 {
            return Ok(0);
        }
        Err("SECREL relocation cannot refer to an absolute symbol")
    }
}

pub trait Target: Copy + Send + Sync + 'static {
    const MACHINE: u16;
    const WORD_SIZE: u32;
    const IS_64: bool = Self::WORD_SIZE == 8;

    const CODEVIEW_CPU: u16;
    const ADDR32NB_RELOCATION: u16;
    const SECTION_RELOCATION: u16;
    const IMPORT_THUNK_SIZE: u32;
    const DELAY_THUNK_SIZE: u32;
    const DELAY_STUB_SIZE: u32;
    const DELAY_UNWIND: &'static [u8];
    const RUNTIME_FUNCTION_SIZE: usize;
    const PADDING: u8;

    // Maximum distance in either direction. Zero disables range
    // extension thunks on targets that don't need them.
    const BRANCH_RANGE: u32;
    const THUNK_SIZE: u32;

    fn write_word(buf: &mut [u8], value: u64) {
        if Self::IS_64 {
            write_ul64(buf, value);
        } else {
            write_ul32(buf, value as u32);
        }
    }

    fn branch_addend(_ty: u16, _data: &[u8], _offset: u32) -> Option<i32> {
        None
    }

    fn write_thunk(_buf: &mut [u8], _rva: u32, _target: u32) {
        unreachable!()
    }

    fn check_options(_args: &mut Args) {}

    fn write_import_thunk(ctx: &Context<Self>, buf: &mut [u8], thunk_rva: u32, iat_rva: u32);

    // On the first call, a function thunk jumps to its DLL's tail thunk,
    // which jumps to the one shared stub that calls __delayLoadHelper2.
    fn write_delay_thunk(ctx: &Context<Self>, buf: &mut [u8], rva: u32, slot: u32, tail: u32);
    fn write_delay_tail(ctx: &Context<Self>, buf: &mut [u8], rva: u32, desc: u32, stub: u32);
    fn write_delay_stub(buf: &mut [u8], rva: u32, helper: u32);
    fn write_delay_pdata(buf: &mut [u8], start: u32, unwind: u32);
    fn sort_pdata(buf: &mut [u8]);

    fn base_reloc(ty: u16) -> Option<u16>;
    fn relocation_field(buf: &mut [u8], ty: u16) -> Result<&mut [u8], &'static str>;
    fn relocate(
        ctx: &Context<Self>,
        buf: &mut [u8],
        ty: u16,
        target: Address,
        place: Address,
    ) -> Result<(), &'static str>;
}

// The unwinder binary-searches RUNTIME_FUNCTION records by BeginAddress.
pub fn sort_pdata<const SIZE: usize>(buf: &mut [u8]) {
    let (entries, tail) = buf.as_chunks_mut::<SIZE>();
    if !tail.is_empty() {
        fatal!("invalid .pdata size: {}", buf.len());
    }
    entries.par_sort_by_key(|entry| read_ul32(entry));
}

#[inline]
pub fn write_addr32(buf: &mut [u8], va: u64) -> Result<(), &'static str> {
    let v = i128::from(va) + i128::from(read_il32(buf));
    write_ul32(buf, u32::try_from(v).map_err(|_| "ADDR32 relocation out of range")?);
    Ok(())
}

#[inline]
pub fn write_rel32(buf: &mut [u8], rva: i64, end: i64) -> Result<(), &'static str> {
    let v = rva.wrapping_sub(end).wrapping_add(i64::from(read_il32(buf)));
    write_il32(buf, i32::try_from(v).map_err(|_| "REL32 relocation out of range")?);
    Ok(())
}

#[inline]
pub fn write_secrel7(buf: &mut [u8], target: Address, place: Address) -> Result<(), &'static str> {
    let v = target.section_offset(place)?.wrapping_add(u32::from(buf[0] & 127));
    if v >= 128 {
        return Err("SECREL7 relocation out of range");
    }
    buf[0] = buf[0] & 128 | v as u8;
    Ok(())
}

#[inline]
pub fn write_section(
    buf: &mut [u8],
    target: Address,
    num_sections: usize,
) -> Result<(), &'static str> {
    // The DBI section map ends with a synthetic segment for
    // absolute symbols, immediately after the PE sections.
    let index = if target.has_section() {
        target.section
    } else {
        u16::try_from(num_sections + 1).map_err(|_| "absolute section index out of range")?
    };
    write_ul16(buf, index.wrapping_add(read_ul16(buf)));
    Ok(())
}
