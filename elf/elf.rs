//! ELF file format definitions.
//!
//! mold is always a cross linker, so file integers must use the target byte
//! order rather than the host byte order. ELF records in archive members may
//! also be unaligned because archives align members to only two bytes. Creating
//! ordinary integer references into such data would be invalid.
//!
//! Integer fields are the byte-backed [`U32`], [`U64`] and related types,
//! which take the [`Target`] and read and write in its byte order
//! at any alignment.
//!
//! Records whose ELF32 and ELF64 forms have the same field order are generic
//! over the target word type. Symbols, program headers and compression
//! headers have genuinely different layouts, so they exist in two forms
//! behind a common trait, and the [`Target`] names the form it uses. Thus
//! the big tables — section headers, symbols and relocations — stay in the
//! input files rather than being copied.

use std::fmt;
use std::marker::PhantomData;

pub use mold_common::record::FileRecord;
pub(crate) use mold_common::record::{
    record_from_bytes, records_from_bytes, records_from_bytes_mut,
};

pub use crate::elf_consts::*;

use crate::arch::{I386, Sparc64, Target, X86_64};

// ELF types
/// An integer stored in the target's byte order. The type carries the
/// target so that a record field needs no accessor of its own.
macro_rules! endian_integer {
    ($name:ident, $int:ty, $size:expr, $read:ident, $write:ident) => {
        #[repr(transparent)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct $name<E: Target> {
            bytes: [u8; $size],
            target: PhantomData<E>,
        }

        // Not derived, so that the comparison does not require `E: Eq`.
        impl<E: Target> PartialEq for $name<E> {
            fn eq(&self, other: &Self) -> bool {
                self.bytes == other.bytes
            }
        }

        impl<E: Target> Eq for $name<E> {}

        impl<E: Target> $name<E> {
            #[inline(always)]
            pub fn new(value: $int) -> Self {
                let mut result = Self::default();
                result.set(value);
                result
            }

            #[inline(always)]
            pub fn get(&self) -> $int {
                E::$read(&self.bytes)
            }

            #[inline(always)]
            pub fn set(&mut self, value: $int) {
                E::$write(&mut self.bytes, value);
            }
        }
    };
}

endian_integer!(U16, u16, 2, read_u16, write_u16);
endian_integer!(U32, u32, 4, read_u32, write_u32);
endian_integer!(U64, u64, 8, read_u64, write_u64);
endian_integer!(I32, i32, 4, read_i32, write_i32);
endian_integer!(I64, i64, 8, read_i64, write_i64);

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U24<E: Target> {
    bytes: [u8; 3],
    target: PhantomData<E>,
}

impl<E: Target> U24<E> {
    #[inline(always)]
    pub fn get(&self) -> u32 {
        if E::IS_LITTLE {
            u32::from_le_bytes([self.bytes[0], self.bytes[1], self.bytes[2], 0])
        } else {
            u32::from_be_bytes([0, self.bytes[0], self.bytes[1], self.bytes[2]])
        }
    }

    #[inline(always)]
    pub fn set(&mut self, value: u32) {
        let bytes = if E::IS_LITTLE { value.to_le_bytes() } else { value.to_be_bytes() };
        if E::IS_LITTLE {
            self.bytes.copy_from_slice(&bytes[..3]);
        } else {
            self.bytes.copy_from_slice(&bytes[1..]);
        }
    }
}

/// The ELF file header.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfEhdr<E: Target> {
    pub e_ident: [u8; 16],
    pub e_type: U16<E>,
    pub e_machine: U16<E>,
    pub e_version: U32<E>,
    pub e_entry: Word<E>,
    pub e_phoff: Word<E>,
    pub e_shoff: Word<E>,
    pub e_flags: U32<E>,
    pub e_ehsize: U16<E>,
    pub e_phentsize: U16<E>,
    pub e_phnum: U16<E>,
    pub e_shentsize: U16<E>,
    pub e_shnum: U16<E>,
    pub e_shstrndx: U16<E>,
}

// SAFETY: all fields are byte-backed integers or bytes, and `repr(C)` does
// not insert padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfEhdr<E> {}

const _: () = assert!(size_of::<ElfEhdr<I386>>() == 52);
const _: () = assert!(size_of::<ElfEhdr<X86_64>>() == 64);
const _: () = assert!(align_of::<ElfEhdr<I386>>() == 1);
const _: () = assert!(align_of::<ElfEhdr<X86_64>>() == 1);

/// A section header.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfShdr<E: Target> {
    pub sh_name: U32<E>,
    pub sh_type: U32<E>,
    pub sh_flags: Word<E>,
    pub sh_addr: Word<E>,
    pub sh_offset: Word<E>,
    pub sh_size: Word<E>,
    pub sh_link: U32<E>,
    pub sh_info: U32<E>,
    pub sh_addralign: Word<E>,
    pub sh_entsize: Word<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfShdr<E> {}

const _: () = assert!(size_of::<ElfShdr<I386>>() == 40);
const _: () = assert!(size_of::<ElfShdr<X86_64>>() == 64);
const _: () = assert!(align_of::<ElfShdr<I386>>() == 1);
const _: () = assert!(align_of::<ElfShdr<X86_64>>() == 1);

/// A program header.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elf64Phdr<E: Target> {
    pub p_type: U32<E>,
    pub p_flags: U32<E>,
    pub p_offset: U64<E>,
    pub p_vaddr: U64<E>,
    pub p_paddr: U64<E>,
    pub p_filesz: U64<E>,
    pub p_memsz: U64<E>,
    pub p_align: U64<E>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elf32Phdr<E: Target> {
    pub p_type: U32<E>,
    pub p_offset: U32<E>,
    pub p_vaddr: U32<E>,
    pub p_paddr: U32<E>,
    pub p_filesz: U32<E>,
    pub p_memsz: U32<E>,
    pub p_flags: U32<E>,
    pub p_align: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for Elf64Phdr<E> {}
// SAFETY: see the Elf64 implementation.
unsafe impl<E: Target> FileRecord for Elf32Phdr<E> {}

const _: () = assert!(size_of::<Elf32Phdr<I386>>() == 32);
const _: () = assert!(size_of::<Elf64Phdr<X86_64>>() == 56);
const _: () = assert!(align_of::<Elf32Phdr<I386>>() == 1);
const _: () = assert!(align_of::<Elf64Phdr<X86_64>>() == 1);

/// The common interface of the two physical program-header layouts.
/// Accessors take and return host integers; the record itself stays in
/// its file representation.
pub trait PhdrRecord: FileRecord + fmt::Debug {
    fn p_type(&self) -> u32;
    fn set_p_type(&mut self, value: u32);
    fn p_flags(&self) -> u32;
    fn set_p_flags(&mut self, value: u32);
    fn p_offset(&self) -> u64;
    fn set_p_offset(&mut self, value: u64);
    fn p_vaddr(&self) -> u64;
    fn set_p_vaddr(&mut self, value: u64);
    fn p_paddr(&self) -> u64;
    fn set_p_paddr(&mut self, value: u64);
    fn p_filesz(&self) -> u64;
    fn set_p_filesz(&mut self, value: u64);
    fn p_memsz(&self) -> u64;
    fn set_p_memsz(&mut self, value: u64);
    fn p_align(&self) -> u64;
    fn set_p_align(&mut self, value: u64);
}

macro_rules! impl_phdr_record {
    ($record:ident) => {
#[rustfmt::skip]
        impl<E: Target> PhdrRecord for $record<E> {

            fn p_type(&self) -> u32 { self.p_type.get() }
            fn set_p_type(&mut self, value: u32) { self.p_type.set(value) }
            fn p_flags(&self) -> u32 { self.p_flags.get() }
            fn set_p_flags(&mut self, value: u32) { self.p_flags.set(value) }
            fn p_offset(&self) -> u64 { ElfWord::get(&self.p_offset) }
            fn set_p_offset(&mut self, value: u64) { ElfWord::set(&mut self.p_offset, value) }
            fn p_vaddr(&self) -> u64 { ElfWord::get(&self.p_vaddr) }
            fn set_p_vaddr(&mut self, value: u64) { ElfWord::set(&mut self.p_vaddr, value) }
            fn p_paddr(&self) -> u64 { ElfWord::get(&self.p_paddr) }
            fn set_p_paddr(&mut self, value: u64) { ElfWord::set(&mut self.p_paddr, value) }
            fn p_filesz(&self) -> u64 { ElfWord::get(&self.p_filesz) }
            fn set_p_filesz(&mut self, value: u64) { ElfWord::set(&mut self.p_filesz, value) }
            fn p_memsz(&self) -> u64 { ElfWord::get(&self.p_memsz) }
            fn set_p_memsz(&mut self, value: u64) { ElfWord::set(&mut self.p_memsz, value) }
            fn p_align(&self) -> u64 { ElfWord::get(&self.p_align) }
            fn set_p_align(&mut self, value: u64) { ElfWord::set(&mut self.p_align, value) }
        }
    };
}

impl_phdr_record!(Elf64Phdr);
impl_phdr_record!(Elf32Phdr);

pub type ElfPhdr<E> = <E as Target>::Phdr;

/// A symbol table entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elf64Sym<E: Target> {
    pub st_name: U32<E>,
    st_info: u8,
    st_other: u8,
    pub st_shndx: U16<E>,
    pub st_value: U64<E>,
    pub st_size: U64<E>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elf32Sym<E: Target> {
    pub st_name: U32<E>,
    pub st_value: U32<E>,
    pub st_size: U32<E>,
    st_info: u8,
    st_other: u8,
    pub st_shndx: U16<E>,
}

// SAFETY: all fields are byte-backed integers or bytes, and `repr(C)` does
// not insert padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for Elf64Sym<E> {}
// SAFETY: see the Elf64 implementation.
unsafe impl<E: Target> FileRecord for Elf32Sym<E> {}

const _: () = assert!(size_of::<Elf32Sym<I386>>() == 16);
const _: () = assert!(size_of::<Elf64Sym<X86_64>>() == 24);
const _: () = assert!(align_of::<Elf32Sym<I386>>() == 1);
const _: () = assert!(align_of::<Elf64Sym<X86_64>>() == 1);

/// The common interface of the two physical symbol layouts. Accessors
/// take and return host integers; the record itself stays in its file
/// representation.
pub trait SymbolRecord: FileRecord + fmt::Debug {
    fn st_name(&self) -> u32;
    fn set_st_name(&mut self, value: u32);
    fn st_value(&self) -> u64;
    fn set_st_value(&mut self, value: u64);
    fn st_size(&self) -> u64;
    fn set_st_size(&mut self, value: u64);
    /// The 16-bit section index, widened so that it compares directly
    /// with the SHN_* constants.
    fn st_shndx(&self) -> u32;
    fn set_st_shndx(&mut self, value: u32);

    // st_info packs the symbol type and binding into one byte.
    fn st_type(&self) -> u32;
    fn set_type(&mut self, ty: u32);
    fn st_bind(&self) -> u32;
    fn set_bind(&mut self, bind: u32);

    // st_other holds the visibility in its low two bits; targets use
    // the remaining bits for their own flags.
    fn st_visibility(&self) -> u32;
    fn set_visibility(&mut self, visibility: u32);
    fn arm64_variant_pcs(&self) -> bool;
    fn set_arm64_variant_pcs(&mut self, value: bool);
    fn mips_pic(&self) -> bool;
    fn set_mips_pic(&mut self, value: bool);
    fn set_mips_plt(&mut self, value: bool);
    fn riscv_variant_cc(&self) -> bool;
    fn set_riscv_variant_cc(&mut self, value: bool);
    fn ppc64_local_entry(&self) -> u8;
    fn set_ppc64_local_entry(&mut self, value: u8);

    #[inline]
    fn is_undef(&self) -> bool {
        self.st_shndx() == SHN_UNDEF
    }

    #[inline]
    fn is_abs(&self) -> bool {
        self.st_shndx() == SHN_ABS
    }

    #[inline]
    fn is_common(&self) -> bool {
        self.st_shndx() == SHN_COMMON
    }

    #[inline]
    fn is_weak(&self) -> bool {
        self.st_bind() == STB_WEAK
    }

    #[inline]
    fn is_undef_weak(&self) -> bool {
        self.is_undef() && self.is_weak()
    }

    #[inline]
    fn ppc64_preserves_r2(&self) -> bool {
        self.ppc64_local_entry() != 1
    }

    #[inline]
    fn ppc64_uses_toc(&self) -> bool {
        self.ppc64_local_entry() > 1
    }
}

macro_rules! impl_symbol_record {
    ($record:ident) => {
#[rustfmt::skip]
        impl<E: Target> SymbolRecord for $record<E> {

            fn st_name(&self) -> u32 { self.st_name.get() }
            fn set_st_name(&mut self, value: u32) { self.st_name.set(value) }
            fn st_value(&self) -> u64 { ElfWord::get(&self.st_value) }
            fn set_st_value(&mut self, value: u64) { ElfWord::set(&mut self.st_value, value) }
            fn st_size(&self) -> u64 { ElfWord::get(&self.st_size) }
            fn set_st_size(&mut self, value: u64) { ElfWord::set(&mut self.st_size, value) }
            fn st_shndx(&self) -> u32 { u32::from(self.st_shndx.get()) }
            fn set_st_shndx(&mut self, value: u32) { self.st_shndx.set(value as u16) }

            fn st_type(&self) -> u32 { u32::from(self.st_info & 0xf) }
            fn st_bind(&self) -> u32 { u32::from(self.st_info >> 4) }
            fn st_visibility(&self) -> u32 { u32::from(self.st_other & 3) }
            fn arm64_variant_pcs(&self) -> bool { self.st_other & 0x80 != 0 }
            fn mips_pic(&self) -> bool { self.st_other & STO_MIPS_PIC as u8 != 0 }
            fn riscv_variant_cc(&self) -> bool { self.st_other & 0x80 != 0 }
            fn ppc64_local_entry(&self) -> u8 { self.st_other >> 5 }

            fn set_type(&mut self, ty: u32) {
                self.st_info = (self.st_info & 0xf0) | (ty as u8 & 0xf);
            }

            fn set_bind(&mut self, bind: u32) {
                self.st_info = (self.st_info & 0x0f) | ((bind as u8) << 4);
            }

            fn set_visibility(&mut self, v: u32) {
                self.st_other = (self.st_other & !3) | (v as u8 & 3);
            }

            fn set_arm64_variant_pcs(&mut self, v: bool) {
                self.st_other = (self.st_other & !0x80) | (u8::from(v) << 7);
            }

            fn set_mips_pic(&mut self, v: bool) {
                let mask = STO_MIPS_PIC as u8;
                self.st_other = (self.st_other & !mask) | if v { mask } else { 0 };
            }

            fn set_mips_plt(&mut self, v: bool) {
                let mask = STO_MIPS_PLT as u8;
                self.st_other = (self.st_other & !mask) | if v { mask } else { 0 };
            }

            fn set_riscv_variant_cc(&mut self, v: bool) {
                self.st_other = (self.st_other & !0x80) | (u8::from(v) << 7);
            }

            fn set_ppc64_local_entry(&mut self, v: u8) {
                self.st_other = (self.st_other & 0x1f) | ((v & 7) << 5);
            }
        }
    };
}

impl_symbol_record!(Elf64Sym);
impl_symbol_record!(Elf32Sym);

pub type ElfSym<E> = <E as Target>::Sym;

/// The pointer-sized integer field of a target.
pub type Word<E> = <E as Target>::Word;

/// A word-sized unsigned integer in an ELF file.
pub trait ElfWord: FileRecord + fmt::Debug + PartialEq + Eq {
    fn new(value: u64) -> Self;
    fn get(&self) -> u64;
    fn set(&mut self, value: u64);
    /// The word as a two's complement integer of its own width.
    fn get_signed(&self) -> i64;
}

// SAFETY: U32 is a transparent wrapper around a byte array.
unsafe impl<E: Target> FileRecord for U32<E> {}

impl<E: Target> ElfWord for U32<E> {
    #[inline(always)]
    fn new(value: u64) -> Self {
        Self::new(value as u32)
    }

    #[inline(always)]
    fn get(&self) -> u64 {
        u64::from(Self::get(self))
    }

    #[inline(always)]
    fn set(&mut self, value: u64) {
        Self::set(self, value as u32);
    }

    #[inline(always)]
    fn get_signed(&self) -> i64 {
        i64::from(Self::get(self) as i32)
    }
}

// SAFETY: U64 is a transparent wrapper around a byte array.
unsafe impl<E: Target> FileRecord for U64<E> {}

impl<E: Target> ElfWord for U64<E> {
    #[inline(always)]
    fn new(value: u64) -> Self {
        Self::new(value)
    }

    #[inline(always)]
    fn get(&self) -> u64 {
        Self::get(self)
    }

    #[inline(always)]
    fn set(&mut self, value: u64) {
        Self::set(self, value);
    }

    #[inline(always)]
    fn get_signed(&self) -> i64 {
        Self::get(self) as i64
    }
}

/// An ELF relocation record in its target-dependent file representation.
pub trait RelRecord: FileRecord + fmt::Debug {
    const IS_RELA: bool;

    fn new(r_offset: u64, r_type: u32, r_sym: u32, r_addend: i64) -> Self;

    fn r_offset(&self) -> u64;
    fn set_r_offset(&mut self, value: u64);
    /// Returns the entire on-disk r_info word in the target's byte order.
    fn r_info(&self) -> u64;
    fn r_type(&self) -> u32;
    fn set_r_type(&mut self, value: u32);
    /// Returns the symbol index without decoding the other relocation fields.
    fn r_sym(&self) -> u32;
    fn set_r_sym(&mut self, value: u32);
    fn r_addend(&self) -> i64;
    fn set_r_addend(&mut self, value: i64);

    /// Returns true if the relocation is of a type used for direct
    /// function calls.
    #[inline(always)]
    fn is_func_call<E: Target>(&self) -> bool {
        E::R_FUNCALL.contains(&self.r_type())
    }

    /// Formats the relocation type name for the given target.
    fn type_name<E: Target>(&self) -> std::borrow::Cow<'static, str> {
        E::rel_to_string(self.r_type())
    }
}

// Depending on the target, ElfRel may or may not contain an r_addend member.
// A relocation record containing r_addend is called RELA; one without it is
// called REL.
//
// For REL records, applying a relocation adds the computed value to the addend
// stored in the section contents. For RELA records, it writes the value
// computed from the explicit addend.
//
// To keep target-independent code uniform, RelRecord::new always accepts an
// addend. REL implementations ignore it.
//
// r_info packs the symbol index and the relocation type into one word. If
// they were separate fields, their order in memory would depend on the byte
// order, so the record keeps the word and the accessors split it.

/// A RELA relocation record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ElfRela<E: Target> {
    r_offset: Word<E>,
    r_info: Word<E>,
    r_addend: Word<E>,
}

/// A REL relocation record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ElfRelNoAddend<E: Target> {
    r_offset: Word<E>,
    r_info: Word<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfRela<E> {}
// SAFETY: see ElfRela.
unsafe impl<E: Target> FileRecord for ElfRelNoAddend<E> {}

const _: () = assert!(size_of::<ElfRela<I386>>() == 12);
const _: () = assert!(size_of::<ElfRela<X86_64>>() == 24);
const _: () = assert!(size_of::<ElfRelNoAddend<I386>>() == 8);
const _: () = assert!(size_of::<ElfRelNoAddend<X86_64>>() == 16);
const _: () = assert!(align_of::<ElfRela<I386>>() == 1);
const _: () = assert!(align_of::<ElfRela<X86_64>>() == 1);
const _: () = assert!(align_of::<ElfRelNoAddend<I386>>() == 1);
const _: () = assert!(align_of::<ElfRelNoAddend<X86_64>>() == 1);

// ELF32 keeps the relocation type in the low 8 bits of r_info and the symbol
// index above them; ELF64 gives each 32 bits.
#[inline(always)]
fn r_info<E: Target>(r_sym: u32, r_type: u32) -> u64 {
    if E::IS_64 {
        u64::from(r_sym) << 32 | u64::from(r_type)
    } else {
        u64::from(r_sym) << 8 | u64::from(r_type & 0xff)
    }
}

#[inline(always)]
fn r_info_sym<E: Target>(r_info: u64) -> u32 {
    if E::IS_64 { (r_info >> 32) as u32 } else { (r_info >> 8) as u32 }
}

#[inline(always)]
fn r_info_type<E: Target>(r_info: u64) -> u32 {
    if E::IS_64 { r_info as u32 } else { (r_info & 0xff) as u32 }
}

#[rustfmt::skip]
impl<E: Target> RelRecord for ElfRela<E> {
    const IS_RELA: bool = true;

    fn new(r_offset: u64, r_type: u32, r_sym: u32, r_addend: i64) -> Self {
        Self {
            r_offset: Word::<E>::new(r_offset),
            r_info: Word::<E>::new(r_info::<E>(r_sym, r_type)),
            r_addend: Word::<E>::new(r_addend as u64),
        }
    }

    fn r_offset(&self) -> u64 { self.r_offset.get() }
    fn set_r_offset(&mut self, value: u64) { self.r_offset.set(value) }
    fn r_info(&self) -> u64 { self.r_info.get() }
    fn r_type(&self) -> u32 { r_info_type::<E>(self.r_info.get()) }
    fn set_r_type(&mut self, value: u32) { self.r_info.set(r_info::<E>(self.r_sym(), value)) }
    fn r_sym(&self) -> u32 { r_info_sym::<E>(self.r_info.get()) }
    fn set_r_sym(&mut self, value: u32) { self.r_info.set(r_info::<E>(value, self.r_type())) }
    fn r_addend(&self) -> i64 { self.r_addend.get_signed() }
    fn set_r_addend(&mut self, value: i64) { self.r_addend.set(value as u64) }
}

#[rustfmt::skip]
impl<E: Target> RelRecord for ElfRelNoAddend<E> {
    const IS_RELA: bool = false;

    fn new(r_offset: u64, r_type: u32, r_sym: u32, _r_addend: i64) -> Self {
        Self {
            r_offset: Word::<E>::new(r_offset),
            r_info: Word::<E>::new(r_info::<E>(r_sym, r_type)),
        }
    }

    fn r_offset(&self) -> u64 { self.r_offset.get() }
    fn set_r_offset(&mut self, value: u64) { self.r_offset.set(value) }
    fn r_info(&self) -> u64 { self.r_info.get() }
    fn r_type(&self) -> u32 { r_info_type::<E>(self.r_info.get()) }
    fn set_r_type(&mut self, value: u32) { self.r_info.set(r_info::<E>(self.r_sym(), value)) }
    fn r_sym(&self) -> u32 { r_info_sym::<E>(self.r_info.get()) }
    fn set_r_sym(&mut self, value: u32) { self.r_info.set(r_info::<E>(value, self.r_type())) }
    fn r_addend(&self) -> i64 { 0 }
    fn set_r_addend(&mut self, _value: i64) {}
}

//
// Target-specific ELF data types
//

/// An N64 dynamic relocation. The symbol index uses the target byte order.
/// Both byte orders store the following four bytes as ssym, type3, type2,
/// type1, so reading them as a big-endian integer puts type1 in the low byte.
/// This makes `r_type()` independent of byte order. Consumers that need
/// the original eight bytes, such as the Android relocation packer, use
/// `r_info()` to read the whole word in the target's byte order.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Elf64MipsRel<E: Target> {
    r_offset: U64<E>,
    r_sym: U32<E>,
    r_type: [u8; 4],
}

/// An N64 relocation in a relocatable object.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Elf64MipsRela<E: Target> {
    rel: Elf64MipsRel<E>,
    r_addend: I64<E>,
}

// SAFETY: all fields are byte-backed integers or bytes, and `repr(C)` does
// not insert padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for Elf64MipsRel<E> {}
// SAFETY: see Elf64MipsRel.
unsafe impl<E: Target> FileRecord for Elf64MipsRela<E> {}

const _: () = assert!(size_of::<Elf64MipsRel<X86_64>>() == 16);
const _: () = assert!(size_of::<Elf64MipsRela<X86_64>>() == 24);
const _: () = assert!(align_of::<Elf64MipsRel<X86_64>>() == 1);
const _: () = assert!(align_of::<Elf64MipsRela<X86_64>>() == 1);

#[rustfmt::skip]
impl<E: Target> RelRecord for Elf64MipsRel<E> {
    const IS_RELA: bool = false;

    fn new(r_offset: u64, r_type: u32, r_sym: u32, _r_addend: i64) -> Self {
        Self {
            r_offset: U64::new(r_offset),
            r_sym: U32::new(r_sym),
            r_type: r_type.to_be_bytes(),
        }
    }

    fn r_offset(&self) -> u64 { self.r_offset.get() }
    fn set_r_offset(&mut self, value: u64) { self.r_offset.set(value) }
    fn r_info(&self) -> u64 { E::read_u64(&self.as_bytes()[8..]) }
    fn r_type(&self) -> u32 { u32::from_be_bytes(self.r_type) }
    fn set_r_type(&mut self, value: u32) { self.r_type = value.to_be_bytes() }
    fn r_sym(&self) -> u32 { self.r_sym.get() }
    fn set_r_sym(&mut self, value: u32) { self.r_sym.set(value) }
    fn r_addend(&self) -> i64 { 0 }
    fn set_r_addend(&mut self, _value: i64) {}
}

#[rustfmt::skip]
impl<E: Target> RelRecord for Elf64MipsRela<E> {
    const IS_RELA: bool = true;

    fn new(r_offset: u64, r_type: u32, r_sym: u32, r_addend: i64) -> Self {
        Self {
            rel: Elf64MipsRel::new(r_offset, r_type, r_sym, 0),
            r_addend: I64::new(r_addend),
        }
    }

    fn r_offset(&self) -> u64 { self.rel.r_offset() }
    fn set_r_offset(&mut self, value: u64) { self.rel.set_r_offset(value) }
    fn r_info(&self) -> u64 { self.rel.r_info() }
    fn r_type(&self) -> u32 { self.rel.r_type() }
    fn set_r_type(&mut self, value: u32) { self.rel.set_r_type(value) }
    fn r_sym(&self) -> u32 { self.rel.r_sym() }
    fn set_r_sym(&mut self, value: u32) { self.rel.set_r_sym(value) }
    fn r_addend(&self) -> i64 { self.r_addend.get() }
    fn set_r_addend(&mut self, value: i64) { self.r_addend.set(value) }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Sparc64Rela {
    r_offset: U64<Sparc64>,
    r_sym: U32<Sparc64>,
    // SPARC keeps a second addend in the upper bits of the type field;
    // its backend separates the two.
    pub(crate) r_type_data: U24<Sparc64>, // SPARC-specific: used for R_SPARC_OLO10
    /// The relocation type proper, without the second addend.
    r_type: u8,
    r_addend: I64<Sparc64>,
}

// SAFETY: all fields are byte-backed integers or bytes, and `repr(C)` does
// not insert padding between fields with alignment one.
unsafe impl FileRecord for Sparc64Rela {}

const _: () = assert!(size_of::<Sparc64Rela>() == 24);
const _: () = assert!(align_of::<Sparc64Rela>() == 1);

#[rustfmt::skip]
impl RelRecord for Sparc64Rela {
    const IS_RELA: bool = true;

    fn new(r_offset: u64, r_type: u32, r_sym: u32, r_addend: i64) -> Self {
        let mut rel = Self::default();
        rel.set_r_offset(r_offset);
        rel.set_r_type(r_type);
        rel.set_r_sym(r_sym);
        rel.set_r_addend(r_addend);
        rel
    }

    fn r_offset(&self) -> u64 { self.r_offset.get() }
    fn set_r_offset(&mut self, value: u64) { self.r_offset.set(value) }
    fn r_info(&self) -> u64 { Sparc64::read_u64(&self.as_bytes()[8..]) }
    fn r_type(&self) -> u32 { u32::from(self.r_type) }
    fn set_r_type(&mut self, value: u32) { self.r_type = value as u8 }
    fn r_sym(&self) -> u32 { self.r_sym.get() }
    fn set_r_sym(&mut self, value: u32) { self.r_sym.set(value) }
    fn r_addend(&self) -> i64 { self.r_addend.get() }
    fn set_r_addend(&mut self, value: i64) { self.r_addend.set(value) }
}

pub type ElfRel<E> = <E as Target>::Rel;
pub type ElfDynRel<E> = <E as Target>::DynRel;

/// Relocation records as they are laid out in a file, read as they are
/// used rather than copied out. Input files hold tens of millions of
/// relocations, which most passes go through once.
pub(crate) fn rels_from_bytes<E: Target>(data: &[u8]) -> &[ElfRel<E>] {
    records_from_bytes(data)
}

/// Mutably views relocation records in their target-dependent file representation.
pub(crate) fn rels_from_bytes_mut<E: Target>(data: &mut [u8]) -> &mut [ElfRel<E>] {
    records_from_bytes_mut(data)
}

/// An entry of the `.dynamic` section.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfDyn<E: Target> {
    pub d_tag: Word<E>,
    pub d_val: Word<E>,
}

// SAFETY: both fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfDyn<E> {}

const _: () = assert!(size_of::<ElfDyn<I386>>() == 8);
const _: () = assert!(size_of::<ElfDyn<X86_64>>() == 16);
const _: () = assert!(align_of::<ElfDyn<I386>>() == 1);
const _: () = assert!(align_of::<ElfDyn<X86_64>>() == 1);

/// The header of a compressed section.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elf64Chdr<E: Target> {
    pub ch_type: U32<E>,
    pub ch_reserved: U32<E>,
    pub ch_size: U64<E>,
    pub ch_addralign: U64<E>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Elf32Chdr<E: Target> {
    pub ch_type: U32<E>,
    pub ch_size: U32<E>,
    pub ch_addralign: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for Elf64Chdr<E> {}
// SAFETY: see the Elf64 implementation.
unsafe impl<E: Target> FileRecord for Elf32Chdr<E> {}

const _: () = assert!(size_of::<Elf32Chdr<I386>>() == 12);
const _: () = assert!(size_of::<Elf64Chdr<X86_64>>() == 24);
const _: () = assert!(align_of::<Elf32Chdr<I386>>() == 1);
const _: () = assert!(align_of::<Elf64Chdr<X86_64>>() == 1);

/// The common interface of the two physical compression-header layouts.
/// Accessors take and return host integers; the record itself stays in
/// its file representation.
pub trait ChdrRecord: FileRecord + fmt::Debug {
    fn ch_type(&self) -> u32;
    fn set_ch_type(&mut self, value: u32);
    fn ch_size(&self) -> u64;
    fn set_ch_size(&mut self, value: u64);
    fn ch_addralign(&self) -> u64;
    fn set_ch_addralign(&mut self, value: u64);
}

macro_rules! impl_chdr_record {
    ($record:ident) => {
#[rustfmt::skip]
        impl<E: Target> ChdrRecord for $record<E> {

            fn ch_type(&self) -> u32 { self.ch_type.get() }
            fn set_ch_type(&mut self, value: u32) { self.ch_type.set(value) }
            fn ch_size(&self) -> u64 { ElfWord::get(&self.ch_size) }
            fn set_ch_size(&mut self, value: u64) { ElfWord::set(&mut self.ch_size, value) }
            fn ch_addralign(&self) -> u64 { ElfWord::get(&self.ch_addralign) }
            fn set_ch_addralign(&mut self, value: u64) {
                ElfWord::set(&mut self.ch_addralign, value)
            }
        }
    };
}

impl_chdr_record!(Elf64Chdr);
impl_chdr_record!(Elf32Chdr);

pub type ElfChdr<E> = <E as Target>::Chdr;

/// A note header.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfNhdr<E: Target> {
    pub n_namesz: U32<E>,
    pub n_descsz: U32<E>,
    pub n_type: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfNhdr<E> {}

const _: () = assert!(size_of::<ElfNhdr<I386>>() == 12);
const _: () = assert!(align_of::<ElfNhdr<I386>>() == 1);

/// A `.gnu.version_r` file entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfVerneed<E: Target> {
    pub vn_version: U16<E>,
    pub vn_cnt: U16<E>,
    pub vn_file: U32<E>,
    pub vn_aux: U32<E>,
    pub vn_next: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfVerneed<E> {}

const _: () = assert!(size_of::<ElfVerneed<I386>>() == 16);

/// A `.gnu.version_r` version entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfVernaux<E: Target> {
    pub vna_hash: U32<E>,
    pub vna_flags: U16<E>,
    pub vna_other: U16<E>,
    pub vna_name: U32<E>,
    pub vna_next: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfVernaux<E> {}

const _: () = assert!(size_of::<ElfVernaux<I386>>() == 16);

/// A `.gnu.version_d` definition entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfVerdef<E: Target> {
    pub vd_version: U16<E>,
    pub vd_flags: U16<E>,
    pub vd_ndx: U16<E>,
    pub vd_cnt: U16<E>,
    pub vd_hash: U32<E>,
    pub vd_aux: U32<E>,
    pub vd_next: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfVerdef<E> {}

const _: () = assert!(size_of::<ElfVerdef<I386>>() == 20);

/// A `.gnu.version_d` name entry.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfVerdaux<E: Target> {
    pub vda_name: U32<E>,
    pub vda_next: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for ElfVerdaux<E> {}

const _: () = assert!(size_of::<ElfVerdaux<I386>>() == 8);

/// SFrame is a simple unwind information format used as a lightweight
/// alternative to .eh_frame. A .sframe section consists of a header, an
/// array of Function Descriptor Entries (FDEs) sorted by PC, and a blob
/// of Frame Row Entries (FREs). mold understands SFrame Version 3.
///
/// https://sourceware.org/binutils/docs/sframe-spec.html
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SFrameHeader<E: Target> {
    pub magic: U16<E>,
    pub version: u8,
    pub flags: u8,
    pub abi_arch: u8,
    pub cfa_fixed_fp_offset: i8,
    pub cfa_fixed_ra_offset: i8,
    pub auxhdr_len: u8,
    pub num_fdes: U32<E>,
    pub num_fres: U32<E>,
    pub fre_len: U32<E>,
    pub fdeoff: U32<E>,
    pub freoff: U32<E>,
}

// SAFETY: all fields are byte-backed integers or bytes, and `repr(C)` does
// not insert padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for SFrameHeader<E> {}

const _: () = assert!(size_of::<SFrameHeader<I386>>() == 28);
const _: () = assert!(align_of::<SFrameHeader<I386>>() == 1);

/// The index part of an SFrame Version 3 FDE. The func_start_offset field
/// is PC-relative (relative to its own address) when the section flag
/// SFRAME_F_FDE_FUNC_START_PCREL is set, which is how mold always emits it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SFrameFdeIdx<E: Target> {
    pub func_start_offset: I64<E>,
    pub func_size: U32<E>,
    pub func_start_fre_off: U32<E>,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` does not insert
// padding between fields with alignment one.
unsafe impl<E: Target> FileRecord for SFrameFdeIdx<E> {}

const _: () = assert!(size_of::<SFrameFdeIdx<I386>>() == 16);
const _: () = assert!(align_of::<SFrameFdeIdx<I386>>() == 1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mips64_relocation_layout() {
        fn check<R: RelRecord>(ty: u32, info: u64, bytes: &[u8]) {
            let offset = 0x0102030405060708;
            let sym = 0x11223344;
            let r = R::parse(bytes);
            assert_eq!(r.r_offset(), offset);
            assert_eq!(r.r_sym(), sym);
            assert_eq!(r.r_type(), ty);
            assert_eq!(r.r_info(), info);
            assert_eq!(r.r_addend(), if R::IS_RELA { -2 } else { 0 });

            assert_eq!(R::new(offset, ty, sym, -2).as_bytes(), bytes);
            let mut r = R::default();
            r.set_r_offset(offset);
            r.set_r_type(ty);
            r.set_r_sym(sym);
            r.set_r_addend(-2);
            assert_eq!(r.as_bytes(), bytes);
        }

        // Only the byte order of the target matters to these records.
        let rel = R_MIPS_REL32 | R_MIPS_64 << 8;
        check::<Elf64MipsRel<X86_64>>(
            rel,
            0x0312_0000_1122_3344,
            &[8, 7, 6, 5, 4, 3, 2, 1, 0x44, 0x33, 0x22, 0x11, 0, 0, 18, 3],
        );
        check::<Elf64MipsRel<Sparc64>>(
            rel,
            0x1122_3344_0000_1203,
            &[1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x22, 0x33, 0x44, 0, 0, 18, 3],
        );

        let rela = R_MIPS_GPREL16 | R_MIPS_SUB << 8 | R_MIPS_HI16 << 16 | RSS_GP << 24;
        check::<Elf64MipsRela<X86_64>>(
            rela,
            0x0718_0501_1122_3344,
            &[
                8, 7, 6, 5, 4, 3, 2, 1, 0x44, 0x33, 0x22, 0x11, 1, 5, 24, 7, 0xfe, 0xff, 0xff,
                0xff, 0xff, 0xff, 0xff, 0xff,
            ],
        );
        check::<Elf64MipsRela<Sparc64>>(
            rela,
            0x1122_3344_0105_1807,
            &[
                1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x22, 0x33, 0x44, 1, 5, 24, 7, 0xff, 0xff, 0xff,
                0xff, 0xff, 0xff, 0xff, 0xfe,
            ],
        );
    }
}
