//! Architecture-specific operations used by the COFF linker.

pub use crate::aarch64::AArch64;
use crate::context::Context;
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

    pub fn plus(self, n: u32) -> Self {
        Self { rva: self.rva.wrapping_add(n), offset: self.offset.wrapping_add(n), ..self }
    }
}

pub trait Target: Copy + Send + Sync + 'static {
    const MACHINE: u16;
    const SECTION_RELOCATION: u16;
    const EMULATIONS: &'static [&'static str];
    const ADDR32NB_RELOCATION: u16;
    const IMPORT_THUNK_SIZE: u32;
    const DELAY_THUNK_SIZE: u32;
    const DELAY_STUB_SIZE: u32;
    const DELAY_UNWIND: &'static [u8];
    const RUNTIME_FUNCTION_SIZE: usize;
    const PADDING: u8;

    fn write_import_thunk(buf: &mut [u8], thunk_rva: u32, iat_rva: u32);

    // On the first call, a function thunk jumps to its DLL's tail thunk,
    // which jumps to the one shared stub that calls __delayLoadHelper2.
    fn write_delay_thunk(buf: &mut [u8], rva: u32, slot: u32, tail: u32);
    fn write_delay_tail(buf: &mut [u8], rva: u32, desc: u32, stub: u32);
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
