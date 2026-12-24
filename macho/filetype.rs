//! Input file type detection, and the architectures of thin and
//! universal (fat) files.

use mold_common::endian::{read_ub32, read_ub64};
use mold_common::fatal;
use mold_common::mem::leak;

use crate::arch::Target;
use crate::macho::*;
use crate::mapped_file::MappedFile;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Unknown,
    Empty,
    Object,
    Dylib,
    Archive,
    /// A TAPI text-based dylib stub (.tbd), a YAML description of a dylib
    /// that ships in SDKs in place of the binary.
    Tapi,
    Fat,
    /// An LLVM bitcode file, produced by -flto; compiled by libLTO at
    /// link time.
    LlvmBitcode,
}

/// The mach header of a 64-bit Mach-O file, or `None` if `data` is not
/// one.
fn macho_header(data: &[u8]) -> Option<MachHeader> {
    if data.len() < size_of::<MachHeader>() {
        return None;
    }
    let hdr = MachHeader::parse(data);
    (hdr.magic.get() == MH_MAGIC_64).then_some(hdr)
}

/// Returns the target name of a Mach-O file, or `None` if it is not a
/// 64-bit Mach-O file for a CPU type we recognize.
pub fn get_macho_target(data: &[u8]) -> Option<&'static str> {
    let hdr = macho_header(data)?;
    let cpu = hdr.cputype.get();
    let name = arch_name(cpu, hdr.cpusubtype.get());
    crate::arch::canonical_name(name).or_else(|| crate::arch::cputype_name(cpu))
}

/// Returns the file type (MH_EXECUTE, MH_BUNDLE, ...) of a 64-bit
/// Mach-O file, or `None` if it is not one.
pub fn get_macho_filetype(data: &[u8]) -> Option<u32> {
    macho_header(data).map(|hdr| hdr.filetype.get())
}

pub fn get_file_type(mf: &MappedFile) -> FileType {
    let data = mf.data();
    if data.is_empty() {
        return FileType::Empty;
    }

    if data.starts_with(b"!<arch>\n") || data.starts_with(b"!<thin>\n") {
        return FileType::Archive;
    }

    if data.starts_with(b"--- !tapi-tbd") || data.starts_with(b"---\narchs:") {
        return FileType::Tapi;
    }
    // TBD version 5 is JSON; the version key may come last in the file
    // (Xcode's eager-linking stubs put it there), so a .tbd that
    // starts with '{' is taken as one.
    if data.starts_with(b"{")
        && (mf.name.extension().is_some_and(|ext| ext == "tbd")
            || data.windows(16).any(|w| w == b"tapi_tbd_version"))
    {
        return FileType::Tapi;
    }

    // LLVM bitcode in the wrapper Apple's compilers put it in. ld-prime
    // knows no raw bitcode ("BC\xc0\xde"), whatever its target: a file
    // of it is of an unknown type, an archive member none it loads.
    if data.starts_with(&0x0b17_c0deu32.to_le_bytes()) {
        return FileType::LlvmBitcode;
    }

    if let Some(hdr) = macho_header(data) {
        return match hdr.filetype.get() {
            MH_OBJECT => FileType::Object,
            MH_DYLIB => FileType::Dylib,
            _ => FileType::Unknown,
        };
    }
    // A universal file's header is big-endian.
    if data.len() >= 8 && matches!(read_ub32(data), FAT_MAGIC | FAT_MAGIC_64) {
        return FileType::Fat;
    }
    FileType::Unknown
}

/// An architecture's name, from a Mach-O CPU type and subtype: one of
/// the subtypes of the CPU types mold links for, or "unknown".
fn arch_name(cputype: u32, cpusubtype: u32) -> &'static str {
    match (cputype, cpusubtype & !CPU_SUBTYPE_MASK) {
        (CPU_TYPE_X86_64, CPU_SUBTYPE_X86_64_H) => "x86_64h",
        (CPU_TYPE_X86_64, _) => "x86_64",
        (CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64E) => "arm64e",
        (CPU_TYPE_ARM64, _) => "arm64",
        _ => "unknown",
    }
}

/// Whether a Mach-O file of `filetype` built for `cputype` and
/// `cpusubtype` is one the link takes: an object must be for exactly its
/// architecture. A dylib can serve other subtypes of its CPU type,
/// except that an arm64e link needs a dylib with signed pointers.
fn takes_arch<E: Target>(filetype: u32, cputype: u32, cpusubtype: u32) -> bool {
    match filetype {
        MH_DYLIB if !E::ARM64E => cputype == E::CPUTYPE,
        _ => arch_name(cputype, cpusubtype) == E::NAME,
    }
}

/// The architecture of a thin object or dylib the link doesn't take
/// (see takes_arch), which ld-prime ignores with a warning.
pub fn foreign_arch<E: Target>(mf: &MappedFile) -> Option<&'static str> {
    let hdr = MachHeader::parse(mf.data());
    let takes = takes_arch::<E>(hdr.filetype.get(), hdr.cputype.get(), hdr.cpusubtype.get());
    (!takes).then(|| arch_name(hdr.cputype.get(), hdr.cpusubtype.get()))
}

/// Whether a thin file the link doesn't take is of its CPU type all the
/// same, an x86_64h object in an x86_64 link: -allow_sub_type_mismatches
/// has ld-prime take it, but for arm64e, whose pointers are signed.
pub fn is_subtype_mismatch<E: Target>(mf: &MappedFile) -> bool {
    let hdr = MachHeader::parse(mf.data());
    !E::ARM64E
        && hdr.cputype.get() == E::CPUTYPE
        && arch_name(hdr.cputype.get(), hdr.cpusubtype.get()) != "arm64e"
}

struct FatArch {
    cputype: u32,
    name: &'static str,
    data: &'static [u8],
}

/// A universal file holds a big-endian table of slices. lipo -fat64
/// widens the file offsets and sizes to 64 bits and adds a reserved
/// word to each entry, regardless of the architectures in the file.
fn fat_arches(mf: &MappedFile) -> impl Iterator<Item = FatArch> + '_ {
    let data = mf.data();
    let wide = read_ub32(data) == FAT_MAGIC_64;
    let entsize = if wide { 32 } else { 20 };
    let count = read_ub32(&data[4..]) as usize;
    // ld-prime accepts up to 16 architectures in either format.
    if count > 16 {
        fatal!("fat file has too many slices ({count}) in '{}'", mf.name.display());
    }
    if count > (data.len() - 8) / entsize {
        fatal!("slice headers extend beyond end of file in '{}'", mf.name.display());
    }
    data[8..].chunks_exact(entsize).take(count).map(move |ent| {
        let cputype = read_ub32(ent);
        let name = arch_name(cputype, read_ub32(&ent[4..]));
        let (off, size) = if wide {
            (read_ub64(&ent[8..]), read_ub64(&ent[16..]))
        } else {
            (u64::from(read_ub32(&ent[8..])), u64::from(read_ub32(&ent[12..])))
        };
        if off > data.len() as u64 || size > data.len() as u64 - off {
            fatal!("{name} slice extends beyond end of file in '{}'", mf.name.display());
        }
        FatArch { cputype, name, data: &data[off as usize..(off + size) as usize] }
    })
}

/// The architectures a fat file has slices for.
pub fn fat_arch_names(mf: &MappedFile) -> Vec<&'static str> {
    fat_arches(mf).map(|arch| arch.name).collect()
}

/// The slice of a fat file the link takes (see takes_arch), if any: the
/// one for exactly its architecture first, but for a dylib whose subtype
/// must match (Args::dylib_subtypes_must_match). With
/// -allow_sub_type_mismatches, one of another subtype of its CPU type
/// will do too, as for a thin file (see is_subtype_mismatch).
pub fn fat_slice<E: Target>(
    args: &crate::cmdline::Args,
    mf: &'static MappedFile,
) -> Option<&'static MappedFile> {
    let (_, data) = fat_arches(mf)
        .filter(|s| s.cputype == E::CPUTYPE && !s.data.is_empty())
        .filter_map(|s| {
            if s.name == E::NAME {
                return Some((0, s.data));
            }
            let dylib = get_macho_filetype(s.data) == Some(MH_DYLIB);
            let rank = if dylib && E::ARM64E {
                return None;
            } else if dylib && !args.dylib_subtypes_must_match {
                1
            } else if args.allow_sub_type_mismatches && s.name != "arm64e" {
                2
            } else {
                return None;
            };
            Some((rank, s.data))
        })
        .min_by_key(|&(rank, _)| rank)?;
    // A universal object inside an archive keeps the member's name,
    // archive and modification time, including for its N_OSO stab.
    let mut name = mf.name.clone();
    if mf.parent.is_none() {
        name.as_mut_os_string().push(format!("(for architecture {})", E::NAME));
    }
    Some(leak(MappedFile { name, data, ..*mf }))
}

/// Splits the name fat_slice gives a fat file's slice into the file's
/// path and the slice's architecture.
pub fn split_fat_arch(name: &[u8]) -> (&[u8], Option<&[u8]>) {
    const TAG: &[u8] = b"(for architecture ";
    match memchr::memmem::find(name, TAG) {
        Some(i) if name.ends_with(b")") => (&name[..i], Some(&name[i + TAG.len()..name.len() - 1])),
        _ => (name, None),
    }
}

/// A file's name without the "(for architecture ...)" that fat_slice
/// gives a fat file's slice, which ld-prime never shows: it names the
/// slice, and the members of a fat archive, by the file's own path.
pub fn without_fat_arch(name: &[u8]) -> Vec<u8> {
    let mut name = name.to_vec();
    if let Some(i) = memchr::memmem::find(&name, b"(for architecture")
        && let Some(len) = name[i..].iter().position(|&c| c == b')')
    {
        name.drain(i..=i + len);
    }
    name
}
