//! Input file classification.

use mold_common::archive_file;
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

/// Whether an ELF relocatable object is really an LTO object.
fn is_lto_obj<E: Target>(data: &[u8], has_gcc_plugin: bool, llvm_fat: bool) -> bool {
    let Some(ehdr) = data.get(..size_of::<ElfEhdr<E>>()).map(record_from_bytes::<ElfEhdr<E>>)
    else {
        return false;
    };
    let Ok(shoff) = usize::try_from(ehdr.e_shoff.get()) else {
        return false;
    };
    if shoff == 0 {
        return false;
    }
    let shdr_size = size_of::<ElfShdr<E>>();
    let Some(first_end) = shoff.checked_add(shdr_size) else {
        return false;
    };
    let Some(first_bytes) = data.get(shoff..first_end) else {
        return false;
    };
    let first = record_from_bytes::<ElfShdr<E>>(first_bytes);

    // e_shnum is a 16-bit field. If an object file contains more than 65279
    // sections, e_shnum is zero and the actual number is stored in the first
    // section header's sh_size field.
    let num_sections = if ehdr.e_shnum.get() == 0 {
        let Ok(num_sections) = usize::try_from(first.sh_size.get()) else {
            return false;
        };
        num_sections
    } else {
        ehdr.e_shnum.get() as usize
    };
    let Some(shdr_bytes_size) = num_sections.checked_mul(shdr_size) else {
        return false;
    };
    let Some(shdr_end) = shoff.checked_add(shdr_bytes_size) else {
        return false;
    };
    let Some(shdr_bytes) = data.get(shoff..shdr_end) else {
        return false;
    };
    let shdrs = records_from_bytes::<ElfShdr<E>>(shdr_bytes);

    // e_shstrndx is a 16-bit field. If .shstrtab's section index is too large,
    // the actual index is stored in the first section header's sh_link field.
    let shstrtab_idx = if u32::from(ehdr.e_shstrndx.get()) == SHN_XINDEX {
        first.sh_link.get() as usize
    } else {
        ehdr.e_shstrndx.get() as usize
    };
    let shstrtab_offset = if has_gcc_plugin || llvm_fat {
        shdrs.get(shstrtab_idx).map(|shdr| shdr.sh_offset.get() as usize)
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
        if let Some(offset) = shstrtab_offset {
            let name = mold_common::bytes::cstr_at(data, offset + shdr.sh_name.get() as usize);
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
        let off = shdr.sh_offset.get() as usize;
        let Some(bytes) = data.get(off..off + shdr.sh_size.get() as usize) else {
            return false;
        };
        if !bytes.len().is_multiple_of(size_of::<ElfSym<E>>()) {
            return false;
        }
        let syms = records_from_bytes::<ElfSym<E>>(bytes).iter();
        let skip = |ty: u32| ty == STT_NOTYPE || ty == STT_FILE || ty == STT_SECTION;

        if let Some(sym) = syms.skip(1).find(|s| !skip(s.st_type()))
            && sym.st_shndx() == SHN_COMMON
        {
            let Some(strtab) = shdrs.get(shdr.sh_link.get() as usize) else {
                return false;
            };
            let name = mold_common::bytes::cstr_at(
                data,
                strtab.sh_offset.get() as usize + sym.st_name() as usize,
            );
            if name.starts_with(b"__gnu_lto_") {
                return true;
            }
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

/// Returns the target name of an ELF file, or `None` if its machine type
/// is not one we recognize.
fn get_elf_target(args: &Args, data: &[u8]) -> Option<&'static str> {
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

    let name = match e_machine {
        EM_386 => "i386",
        EM_X86_64 => "x86_64",
        EM_ARM if is_le => "arm32",
        EM_ARM => "arm32be",
        EM_AARCH64 if is_le => "arm64",
        EM_AARCH64 => "arm64be",
        EM_RISCV => match (is_le, is_64) {
            (true, true) => "riscv64",
            (true, false) => "riscv32",
            (false, true) => "riscv64be",
            (false, false) => "riscv32be",
        },
        EM_PPC => "ppc32",
        // ELFv1 is big-endian and ELFv2 is little-endian by convention, but
        // the correspondence is not a rule; musl for example uses ELFv2 on
        // big-endian too. No one uses ELFv1 on little-endian, so treat it as
        // unrecognizable rather than silently linking it against the wrong ABI.
        //
        // An ABI version of 0 means unspecified. Hand-written assembly files
        // usually don't specify it, so on big-endian, such a file goes with
        // whichever ABI the other input files use.
        EM_PPC64 => match (is_le, e_flags & EF_PPC64_ABI) {
            (true, 0 | 2) => "ppc64v2",
            (false, 0) if args.emulation == "ppc64v2be" => "ppc64v2be",
            (false, 0 | 1) => "ppc64v1",
            (false, 2) => "ppc64v2be",
            _ => return None,
        },
        EM_S390X => "s390x",
        EM_SPARC64 => "sparc64",
        EM_68K => "m68k",
        EM_SH if is_le => "sh4",
        EM_SH => "sh4be",
        EM_LOONGARCH if is_64 => "loongarch64",
        EM_LOONGARCH => "loongarch32",
        _ => return None,
    };
    Some(name)
}

// Reads the beginning of a given file and returns its target name
// (e.g. "x86_64" or "i386").
pub fn get_machine_type(args: &Args, mf: &'static MappedFile) -> Option<&'static str> {
    match get_file_type(args, mf) {
        FileType::ElfObj | FileType::ElfDso | FileType::ElfLtoObj => {
            get_elf_target(args, mf.data())
        }
        FileType::Ar | FileType::ThinAr => archive_file::read_archive_members(&args.chroot, mf)
            .find(|child| {
                matches!(get_file_type(args, child), FileType::ElfObj | FileType::ElfLtoObj)
            })
            .and_then(|child| get_elf_target(args, child.data())),
        _ => None,
    }
}
