//! i386 COFF relocations and import thunks.

use mold_common::endian::*;
use mold_common::fatal;

use crate::arch::{self, Address, Target};
use crate::cmdline::{Args, Export};
use crate::coff::*;
use crate::context::Context;

#[derive(Clone, Copy)]
pub struct I386;

// MinGW's .def and -export: use foo@4 for the COFF symbol _foo@4.
// MSVC already includes the leading underscore on __stdcall names.
pub fn is_decorated(name: &[u8], mingw: bool) -> bool {
    if mingw {
        matches!(name.first(), Some(b'?' | b'@')) || name.windows(2).any(|w| w == b"@@")
    } else {
        name.starts_with(b"?") || name.contains(&b'@')
    }
}

// /export and .def use C names. Prefix both the implementation and
// the import library symbol, leaving the DLL's public name unchanged.
pub fn decorate_exports(exports: &mut [Export], mingw: bool) {
    for e in exports {
        if e.forward_to.is_none() {
            if is_decorated(e.target.as_bytes(), mingw) {
                continue;
            }
            e.target.insert(0, '_');
        }
        let name = e.import_symbol.as_deref().unwrap_or(&e.name);
        if !is_decorated(name.as_bytes(), mingw) {
            e.import_symbol = Some(format!("_{name}"));
        }
    }
}

// MSVC uses the actual COFF symbol in .drectve. Strip the
// __cdecl prefix only from the DLL's public name.
pub fn undecorate_exports(exports: &mut [Export]) {
    for e in exports {
        if e.name.starts_with('_')
            && !is_decorated(e.name.as_bytes(), false)
            && e.import_symbol.is_none()
        {
            e.import_symbol = Some(e.name.clone());
            e.name.remove(0);
        }
    }
}

// The suffix gives the argument size in bytes. __stdcall and __fastcall
// use _foo@N and @foo@N, while __vectorcall uses foo@@N.
pub fn function_name(name: &[u8]) -> Option<&[u8]> {
    let pos = memchr::memrchr(b'@', name)?;
    let (end, args) = (&name[..pos], &name[pos + 1..]);
    if args.is_empty() || !args.iter().all(u8::is_ascii_digit) {
        return None;
    }
    match end {
        [name @ .., b'@'] => Some(name),
        [b'_' | b'@', name @ ..] => Some(name),
        _ => None,
    }
}

impl Target for I386 {
    const MACHINE: u16 = IMAGE_FILE_MACHINE_I386;
    const WORD_SIZE: u32 = 4;
    const CODEVIEW_CPU: u16 = 7; // CV_CFL_PENTIUMIII
    const ADDR32NB_RELOCATION: u16 = IMAGE_REL_I386_DIR32NB;
    const SECTION_RELOCATION: u16 = IMAGE_REL_I386_SECTION;
    const IMPORT_THUNK_SIZE: u32 = 6;
    const DELAY_THUNK_SIZE: u32 = 16;
    const DELAY_STUB_SIZE: u32 = STUB.len() as u32;
    const DELAY_UNWIND: &'static [u8] = &[];
    const RUNTIME_FUNCTION_SIZE: usize = 0;
    const PADDING: u8 = 0xcc;
    const BRANCH_RANGE: u32 = 0;
    const THUNK_SIZE: u32 = 0;

    fn check_options(args: &mut Args) {
        if args.image_base.is_some_and(|base| base > u64::from(u32::MAX)) {
            fatal!("/base exceeds 32 bits for x86");
        }
    }

    fn write_import_thunk(ctx: &Context<Self>, buf: &mut [u8], _rva: u32, iat: u32) {
        // jmp dword ptr [IAT]
        buf[..2].copy_from_slice(&[0xff, 0x25]);
        write_ul32(&mut buf[2..], (ctx.image_base as u32).wrapping_add(iat));
    }

    fn write_delay_thunk(ctx: &Context<Self>, buf: &mut [u8], rva: u32, slot: u32, tail: u32) {
        write_leaf(buf, rva, (ctx.image_base as u32).wrapping_add(slot), tail);
    }

    fn write_delay_tail(ctx: &Context<Self>, buf: &mut [u8], rva: u32, desc: u32, stub: u32) {
        write_leaf(buf, rva, (ctx.image_base as u32).wrapping_add(desc), stub);
    }

    fn write_delay_stub(buf: &mut [u8], rva: u32, helper: u32) {
        buf[..STUB.len()].copy_from_slice(STUB);
        buf[STUB.len()..].fill(Self::PADDING);
        write_ul32(&mut buf[44..], helper.wrapping_sub(rva + 48));
    }

    // i386 uses stack-based exception handling instead of .pdata.
    fn write_delay_pdata(_buf: &mut [u8], _start: u32, _unwind: u32) {
        unreachable!()
    }

    fn sort_pdata(_buf: &mut [u8]) {
        unreachable!()
    }

    fn base_reloc(ty: u16) -> Option<u16> {
        (ty == IMAGE_REL_I386_DIR32).then_some(IMAGE_REL_BASED_HIGHLOW)
    }

    #[inline]
    fn relocation_field(buf: &mut [u8], ty: u16) -> Result<&mut [u8], &'static str> {
        let size = match ty {
            IMAGE_REL_I386_ABSOLUTE => 0,
            IMAGE_REL_I386_SECTION => 2,
            IMAGE_REL_I386_SECREL7 => 1,
            IMAGE_REL_I386_DIR32
            | IMAGE_REL_I386_DIR32NB
            | IMAGE_REL_I386_REL32
            | IMAGE_REL_I386_SECREL => 4,
            _ => return Err("unsupported i386 relocation"),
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
        let va = target.va(ctx.image_base) as u32;
        let rva = va.wrapping_sub(ctx.image_base as u32);
        // A 32-bit displacement can reach the entire address space.
        let value = match ty {
            IMAGE_REL_I386_ABSOLUTE => return Ok(()),
            IMAGE_REL_I386_DIR32 => va,
            IMAGE_REL_I386_DIR32NB => rva,
            IMAGE_REL_I386_REL32 => rva.wrapping_sub(place.rva).wrapping_sub(4),
            IMAGE_REL_I386_SECTION => {
                return arch::write_section(buf, target, ctx.output_sections.len());
            }
            IMAGE_REL_I386_SECREL => target.section_offset(place)?,
            IMAGE_REL_I386_SECREL7 => return arch::write_secrel7(buf, target, place),
            _ => unreachable!(),
        };
        write_ul32(buf, value.wrapping_add(read_ul32(buf)));
        Ok(())
    }
}

// The first thunk pushes the address of the IAT slot and the second
// pushes the DLL descriptor. Both operands need base relocations.
fn write_leaf(buf: &mut [u8], rva: u32, arg: u32, next: u32) {
    buf[0] = 0x68; // push imm32
    write_ul32(&mut buf[1..], arg);
    buf[5] = 0xe9; // jmp rel32
    write_ul32(&mut buf[6..], next.wrapping_sub(rva + 10));
    buf[10..I386::DELAY_THUNK_SIZE as usize].fill(I386::PADDING);
}

// Preserve arguments for __fastcall, __thiscall and __vectorcall.
// The helper is __stdcall and pops its own two arguments. Leave the
// original caller's return address and stack arguments in place.
#[rustfmt::skip]
const STUB: &[u8] = &[
    0x51, 0x52,                      // push ecx; push edx
    0x83, 0xec, 0x60,                // sub esp, 96
    0x0f, 0x11, 0x44, 0x24, 0x00,    // movups [esp], xmm0
    0x0f, 0x11, 0x4c, 0x24, 0x10,    // movups [esp+16], xmm1
    0x0f, 0x11, 0x54, 0x24, 0x20,    // movups [esp+32], xmm2
    0x0f, 0x11, 0x5c, 0x24, 0x30,    // movups [esp+48], xmm3
    0x0f, 0x11, 0x64, 0x24, 0x40,    // movups [esp+64], xmm4
    0x0f, 0x11, 0x6c, 0x24, 0x50,    // movups [esp+80], xmm5
    0xff, 0x74, 0x24, 0x6c,          // push [esp+108] (slot)
    0xff, 0x74, 0x24, 0x6c,          // push [esp+108] (descriptor)
    0xe8, 0, 0, 0, 0,                // call ___delayLoadHelper2@8
    0x0f, 0x10, 0x44, 0x24, 0x00,    // movups xmm0, [esp]
    0x0f, 0x10, 0x4c, 0x24, 0x10,    // movups xmm1, [esp+16]
    0x0f, 0x10, 0x54, 0x24, 0x20,    // movups xmm2, [esp+32]
    0x0f, 0x10, 0x5c, 0x24, 0x30,    // movups xmm3, [esp+48]
    0x0f, 0x10, 0x64, 0x24, 0x40,    // movups xmm4, [esp+64]
    0x0f, 0x10, 0x6c, 0x24, 0x50,    // movups xmm5, [esp+80]
    0x83, 0xc4, 0x60,                // add esp, 96
    0x5a, 0x59,                      // pop edx; pop ecx
    0x83, 0xc4, 0x08,                // add esp, 8
    0xff, 0xe0,                      // jmp eax
];
