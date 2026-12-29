//! Input file classification.

use mold_common::archive_file;
use mold_common::bytes::cstr_at;
use mold_common::mapped_file::MappedFile;

use crate::arch::{self, Target};
use crate::cmdline::Args;
use crate::elf::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Unknown,
    Empty,
    ElfObj,
    ElfDso,
    Ar,
    ThinAr,
    Text,
    ElfLtoObj,
    LlvmBitcode,
}

fn is_text_file(data: &[u8]) -> bool {
    let is_text = |c: u8| c.is_ascii_graphic() || c == b' ' || c == b'\n' || c == b'\t';
    data.len() >= 4 && data[..4].iter().all(|&c| is_text(c))
}

// Return the section headers and the index of the section name table.
fn section_headers<E: Target>(data: &[u8]) -> Option<(&[ElfShdr<E>], usize)> {
    let ehdr = record_from_bytes::<ElfEhdr<E>>(data.get(..size_of::<ElfEhdr<E>>())?);
    let shoff = usize::try_from(ehdr.e_shoff.get()).ok()?;
    if shoff == 0 {
        return None;
    }
    let size = size_of::<ElfShdr<E>>();
    let table = data.get(shoff..)?;
    let first = record_from_bytes::<ElfShdr<E>>(table.get(..size)?);

    // e_shnum is a 16-bit field. If an object file contains more than 65279
    // sections, e_shnum is zero and the actual number is stored in the first
    // section header's sh_size field.
    let num_sections = if ehdr.e_shnum.get() == 0 {
        usize::try_from(first.sh_size.get()).ok()?
    } else {
        ehdr.e_shnum.get() as usize
    };
    let shdrs = records_from_bytes::<ElfShdr<E>>(table.get(..num_sections.checked_mul(size)?)?);

    // e_shstrndx is a 16-bit field. If .shstrtab's section index is too large,
    // the actual index is stored in the first section header's sh_link field.
    let shstrtab_idx = if u32::from(ehdr.e_shstrndx.get()) == SHN_XINDEX {
        first.sh_link.get() as usize
    } else {
        ehdr.e_shstrndx.get() as usize
    };
    Some((shdrs, shstrtab_idx))
}

fn contents<'a, E: Target>(data: &'a [u8], shdr: &ElfShdr<E>) -> Option<&'a [u8]> {
    let off = usize::try_from(shdr.sh_offset.get()).ok()?;
    let size = usize::try_from(shdr.sh_size.get()).ok()?;
    data.get(off..)?.get(..size)
}

fn symbols<'a, E: Target>(data: &'a [u8], shdr: &ElfShdr<E>) -> Option<&'a [ElfSym<E>]> {
    let bytes = contents(data, shdr)?;
    if !bytes.len().is_multiple_of(size_of::<ElfSym<E>>()) {
        return None;
    }
    Some(records_from_bytes::<ElfSym<E>>(bytes))
}

/// Whether an ELF relocatable object is really an LTO object.
fn is_lto_obj<E: Target>(data: &[u8], has_gcc_plugin: bool, llvm_fat: bool) -> bool {
    let Some((shdrs, idx)) = section_headers::<E>(data) else { return false };
    let shstrtab = if has_gcc_plugin || llvm_fat {
        shdrs.get(idx).and_then(|s| contents(data, s))
    } else {
        None
    };

    for shdr in shdrs {
        // GCC FAT LTO objects contain both regular ELF sections and GCC-
        // specific LTO sections, so that they can be linked as LTO objects if
        // the LTO linker plugin is available and fall back to regular
        // objects otherwise. A GCC FAT LTO object can be identified by the
        // presence of a `.gnu.lto_.symtab` section.
        //
        // LLVM FAT LTO objects are the same kind of file. Their bitcode is
        // in a `.llvm.lto` section.
        if let Some(names) = shstrtab {
            let name = cstr_at(names, shdr.sh_name.get() as usize);
            if has_gcc_plugin && name.starts_with(b".gnu.lto_.symtab.") {
                return true;
            }
            if llvm_fat && name == b".llvm.lto" {
                return true;
            }
        }

        if shdr.sh_type.get() != SHT_SYMTAB {
            continue;
        }

        // A GCC non-FAT LTO object contains only section symbols followed by
        // a common symbol whose name is `__gnu_lto_slim` (or `__gnu_lto_v1`
        // for older GCC releases).
        let Some(syms) = symbols(data, shdr) else { return false };
        let skip = |ty: u32| ty == STT_NOTYPE || ty == STT_FILE || ty == STT_SECTION;

        if let Some(sym) = syms.iter().skip(1).find(|s| !skip(s.st_type()))
            && sym.st_shndx() == SHN_COMMON
            && let Some(strtab) = shdrs.get(shdr.sh_link.get() as usize)
            && let Some(names) = contents(data, strtab)
            && cstr_at(names, sym.st_name() as usize).starts_with(b"__gnu_lto_")
        {
            return true;
        }
        break;
    }
    false
}

/// Classifies a file by its contents.
pub fn get_file_type(args: &Args, mf: &MappedFile) -> FileType {
    let data = mf.data();
    if data.is_empty() {
        return FileType::Empty;
    }

    // GCC FAT LTO objects can be linked as regular ELF objects. If the active
    // plugin is LLVM's, treat them as regular objects so that we can fall back
    // to native code instead of routing them through GCC LTO handling.
    let plugin = args.plugin.as_os_str().as_encoded_bytes();
    let has_llvm_plugin = memchr::memmem::find(plugin, b"LLVMgold.").is_some();
    let has_gcc_plugin = !plugin.is_empty() && !has_llvm_plugin;

    // lld uses the bitcode in LLVM FAT LTO objects only if --fat-lto-objects
    // is given, and GNU ld whenever it has LLVM's plugin. We do what lld does
    // if the option or its negation is given, and what GNU ld does otherwise.
    let llvm_fat = args.fat_lto_objects.unwrap_or(has_llvm_plugin);

    if data.starts_with(b"\x7fELF") && data.len() >= 20 {
        let is_le = data[EI_DATA as usize] == ELFDATA2LSB as u8;
        let is_32 = data[EI_CLASS as usize] == ELFCLASS32 as u8;
        let e_type = if is_le {
            u16::from_le_bytes([data[16], data[17]]) as u32
        } else {
            u16::from_be_bytes([data[16], data[17]]) as u32
        };

        if e_type == ET_REL {
            let is_lto = match (is_le, is_32) {
                (true, true) => is_lto_obj::<arch::I386>(data, has_gcc_plugin, llvm_fat),
                (true, false) => is_lto_obj::<arch::X86_64>(data, has_gcc_plugin, llvm_fat),
                (false, true) => is_lto_obj::<arch::M68k>(data, has_gcc_plugin, llvm_fat),
                (false, false) => is_lto_obj::<arch::Sparc64>(data, has_gcc_plugin, llvm_fat),
            };
            return if is_lto { FileType::ElfLtoObj } else { FileType::ElfObj };
        }
        if e_type == ET_DYN {
            return FileType::ElfDso;
        }
        return FileType::Unknown;
    }

    if data.starts_with(b"!<arch>\n") {
        return FileType::Ar;
    }
    if data.starts_with(b"!<thin>\n") {
        return FileType::ThinAr;
    }
    if is_text_file(data) {
        return FileType::Text;
    }
    if data.starts_with(b"\xde\xc0\x17\x0b") || data.starts_with(b"BC\xc0\xde") {
        return FileType::LlvmBitcode;
    }
    FileType::Unknown
}

// Big-endian PPC64 files with no ABI specified in e_flags may have
// function descriptors (ELFv1) or local entry points (ELFv2). Assembly
// files with neither can be used with either ABI.
fn infer_ppc64_abi(data: &[u8]) -> &'static str {
    let Some((shdrs, idx)) = section_headers::<arch::Ppc64V1>(data) else { return "ppc64be" };
    if let Some(names) = shdrs.get(idx).and_then(|s| contents(data, s))
        && shdrs
            .iter()
            .any(|s| s.sh_size.get() != 0 && cstr_at(names, s.sh_name.get() as usize) == b".opd")
    {
        return "ppc64v1be";
    }
    for shdr in shdrs {
        if matches!(shdr.sh_type.get(), SHT_SYMTAB | SHT_DYNSYM)
            && let Some(syms) = symbols(data, shdr)
            && syms.iter().any(|sym| sym.ppc64_local_entry() != 0)
        {
            return "ppc64v2be";
        }
    }
    "ppc64be"
}

/// Returns the target name of an ELF file, or `None` if its machine type
/// is not one we recognize.
pub fn get_elf_target(data: &[u8]) -> Option<&'static str> {
    if data.len() < 52 {
        return None;
    }
    let is_le = data[EI_DATA as usize] == ELFDATA2LSB as u8;
    let is_64 = data[EI_CLASS as usize] == ELFCLASS64 as u8;
    let read_u16 = |off: usize| {
        let b = [data[off], data[off + 1]];
        if is_le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) }
    };
    let read_u32 = |off: usize| {
        let b = [data[off], data[off + 1], data[off + 2], data[off + 3]];
        if is_le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) }
    };
    let e_machine = read_u16(18) as u32;
    // e_flags follows the three word-sized fields after e_version.
    let e_flags = read_u32(if is_64 { 48 } else { 36 });
    let ppc64_abi = e_flags & EF_PPC64_ABI;
    let mips_abi2 = e_flags & EF_MIPS_ABI2 != 0;

    Some(match (e_machine, is_le, is_64) {
        (EM_386, _, _) => "i386",
        (EM_X86_64, _, _) => "x86_64",
        (EM_ARM, true, _) => "arm32",
        (EM_ARM, false, _) => "arm32be",
        (EM_AARCH64, true, _) => "arm64",
        (EM_AARCH64, false, _) => "arm64be",
        (EM_RISCV, true, true) => "riscv64",
        (EM_RISCV, true, false) => "riscv32",
        (EM_RISCV, false, true) => "riscv64be",
        (EM_RISCV, false, false) => "riscv32be",
        (EM_PPC, _, _) => "ppc32",
        (EM_PPC64, true, _) if ppc64_abi == 0 || ppc64_abi == 2 => "ppc64v2le",
        (EM_PPC64, false, _) if ppc64_abi == 0 => infer_ppc64_abi(data),
        (EM_PPC64, false, _) if ppc64_abi == 1 => "ppc64v1be",
        (EM_PPC64, false, _) if ppc64_abi == 2 => "ppc64v2be",
        (EM_S390X, _, _) => "s390x",
        (EM_SPARC64, _, _) => "sparc64",
        (EM_68K, _, _) => "m68k",
        (EM_MIPS, true, false) if mips_abi2 => "mipsn32el",
        (EM_MIPS, false, false) if mips_abi2 => "mipsn32",
        (EM_MIPS, true, true) => "mips64el",
        (EM_MIPS, true, false) => "mipsel",
        (EM_MIPS, false, true) => "mips64",
        (EM_MIPS, false, false) => "mips",
        (EM_SH, true, _) => "sh4",
        (EM_SH, false, _) => "sh4be",
        (EM_LOONGARCH, _, true) => "loongarch64",
        (EM_LOONGARCH, _, false) => "loongarch32",
        _ => return None,
    })
}

pub fn get_machine_type(
    args: &Args,
    mf: &'static MappedFile,
    ty: FileType,
) -> Option<&'static str> {
    match ty {
        FileType::ElfObj | FileType::ElfDso | FileType::ElfLtoObj => get_elf_target(mf.data()),
        FileType::Ar | FileType::ThinAr => {
            let mut target = None;
            for child in archive_file::read_archive_members(&args.chroot, mf) {
                if matches!(get_file_type(args, child), FileType::ElfObj | FileType::ElfLtoObj) {
                    target = get_elf_target(child.data());
                    if target != Some("ppc64be") {
                        break;
                    }
                }
            }
            target
        }
        _ => None,
    }
}
