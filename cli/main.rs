//! Select the ELF, Mach-O or PE/COFF linker and the target architecture.
//! Each target is instantiated in a crate of its own so that the compiler
//! can build them in parallel, and a feature per target decides which of
//! them are built in.

// rustc emits asynchronous unwind tables, which compact unwind can't
// encode, so the unwind info of most functions goes to __eh_frame. In a
// debug build, that section exceeds the 16 MiB that compact unwind can
// refer to, and Apple's ld warns about that. The warning concerns only
// the speed of unwinding, so we keep rustc from reporting it.
#![cfg_attr(all(target_vendor = "apple", debug_assertions), allow(linker_messages))]

use mold_elf::driver::Cmdline;
use std::path::Path;

// A Rust executable can define only one global allocator, so select mimalloc
// here rather than in the linker library.
#[cfg(not(feature = "system-allocator"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

type LinkFn = fn(Cmdline) -> Option<&'static str>;
type MachoLinkFn = fn(mold_macho::driver::ParsedArgs);

// Each target has its own monomorphized link function. The ELF linker
// starts with the first enabled target and switches to the matching
// function if the inputs are for another target. The Mach-O linker finds
// the target as it parses the options, and calls its function.
const ELF_TARGETS: &[(&str, LinkFn)] = &[
    #[cfg(feature = "x86_64")]
    ("x86_64", mold_elf_x86_64::link),
    #[cfg(feature = "i386")]
    ("i386", mold_elf_i386::link),
    #[cfg(feature = "arm32")]
    ("arm32", mold_elf_arm32::link),
    #[cfg(feature = "arm32be")]
    ("arm32be", mold_elf_arm32be::link),
    #[cfg(feature = "arm64")]
    ("arm64", mold_elf_arm64::link),
    #[cfg(feature = "arm64be")]
    ("arm64be", mold_elf_arm64be::link),
    #[cfg(feature = "riscv64")]
    ("riscv64", mold_elf_riscv64::link),
    #[cfg(feature = "riscv64be")]
    ("riscv64be", mold_elf_riscv64be::link),
    #[cfg(feature = "riscv32")]
    ("riscv32", mold_elf_riscv32::link),
    #[cfg(feature = "riscv32be")]
    ("riscv32be", mold_elf_riscv32be::link),
    #[cfg(feature = "ppc64v2")]
    ("ppc64v2", mold_elf_ppc64v2::link),
    #[cfg(feature = "ppc32")]
    ("ppc32", mold_elf_ppc32::link),
    #[cfg(feature = "ppc64v1")]
    ("ppc64v1", mold_elf_ppc64v1::link),
    #[cfg(feature = "s390x")]
    ("s390x", mold_elf_s390x::link),
    #[cfg(feature = "sparc64")]
    ("sparc64", mold_elf_sparc64::link),
    #[cfg(feature = "m68k")]
    ("m68k", mold_elf_m68k::link),
    #[cfg(feature = "sh4")]
    ("sh4", mold_elf_sh4::link),
    #[cfg(feature = "sh4be")]
    ("sh4be", mold_elf_sh4be::link),
    #[cfg(feature = "loongarch64")]
    ("loongarch64", mold_elf_loongarch64::link),
    #[cfg(feature = "loongarch32")]
    ("loongarch32", mold_elf_loongarch32::link),
];

const MACHO_TARGETS: &[(&str, MachoLinkFn)] = &[
    #[cfg(feature = "macho-arm64")]
    ("arm64", mold_macho_arm64::link),
    #[cfg(feature = "macho-arm64e")]
    ("arm64e", mold_macho_arm64e::link),
    #[cfg(feature = "macho-x86_64")]
    ("x86_64", mold_macho_x86_64::link),
];

fn link_fn<F: Copy>(targets: &[(&str, F)], target: &str) -> F {
    for &(name, link) in targets {
        if name == target {
            return link;
        }
    }
    eprintln!(
        "mold: unsupported target: {target}; rebuild mold with the appropriate target support"
    );
    std::process::exit(1);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoffKind {
    X86_64,
    Arm64,
}

fn pe_kind_of_emulation(emulation: &[u8]) -> Option<CoffKind> {
    match emulation {
        b"i386pep" | b"i386pe" => Some(CoffKind::X86_64),
        b"aarch64pe" | b"arm64pe" => Some(CoffKind::Arm64),
        _ => None,
    }
}

fn emulation_pe_kind(args: &[impl AsRef<std::ffi::OsStr>]) -> Option<CoffKind> {
    for (i, arg) in args.iter().enumerate().skip(1) {
        let bytes = arg.as_ref().as_encoded_bytes();
        if bytes == b"--" {
            break;
        }
        if let Some(kind) = bytes.strip_prefix(b"-m").and_then(pe_kind_of_emulation) {
            return Some(kind);
        }
        if bytes == b"-m"
            && let Some(kind) = args
                .get(i + 1)
                .and_then(|next| pe_kind_of_emulation(next.as_ref().as_encoded_bytes()))
        {
            return Some(kind);
        }
    }
    None
}

fn argv0_pe_kind(name: &[u8]) -> Option<CoffKind> {
    match name {
        b"x86_64-w64-mingw32-ld" | b"mingw" => Some(CoffKind::X86_64),
        b"aarch64-w64-mingw32-ld" => Some(CoffKind::Arm64),
        _ => None,
    }
}

fn pe_kind_of_machine(machine: u16) -> Option<CoffKind> {
    match machine {
        0x8664 => Some(CoffKind::X86_64),
        0xaa64 => Some(CoffKind::Arm64),
        _ => None,
    }
}

/// The machine type of the first PE/COFF object or image at `path`,
/// if any. Archives are walked a few members in, skipping the symbol
/// index and string table; thin archives are not chased.
fn peek_pe_machine(path: &Path) -> Option<u16> {
    use std::io::{Read, Seek, SeekFrom};

    fn known(machine: u16) -> Option<u16> {
        match machine {
            0x8664 | 0xaa64 => Some(machine),
            _ => None,
        }
    }
    fn word(buf: &[u8]) -> u16 {
        u16::from_le_bytes([buf[0], buf[1]])
    }
    // Short imports and big objects carry their machine in the
    // fourth word, after a 0x0000/0xffff signature pair.
    fn object_machine(buf: &[u8]) -> Option<u16> {
        if word(buf) == 0 && buf.len() >= 8 && word(&buf[2..]) == 0xffff {
            known(word(&buf[6..]))
        } else {
            known(word(buf))
        }
    }

    let mut file = std::fs::File::open(path).ok()?;
    let mut magic = [0u8; 64];
    let n = file.read(&mut magic).ok()?;
    if n < 8 {
        return None;
    }
    if magic.starts_with(b"!<arch>\n") || magic.starts_with(b"!<thin>\n") {
        let thin = magic.starts_with(b"!<thin>\n");
        let mut offset = 8u64;
        for _ in 0..16 {
            let mut hdr = [0u8; 60];
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.read_exact(&mut hdr).ok()?;
            if &hdr[58..60] != b"`\n" {
                return None;
            }
            let size: u64 = std::str::from_utf8(&hdr[48..58]).ok()?.trim().parse().ok()?;
            offset += 60 + size + (size & 1);
            if thin || hdr[0] == b'/' {
                continue;
            }
            let mut body = [0u8; 8];
            file.read_exact(&mut body).ok()?;
            if let Some(machine) = object_machine(&body) {
                return Some(machine);
            }
            // Machine-independent alias objects have machine 0 and
            // are skipped. A member that is not a COFF object at
            // all ends the search.
            if word(&body) != 0 {
                return None;
            }
        }
        return None;
    }
    if magic.starts_with(b"MZ") {
        let pe = u32::from_le_bytes(magic[60..64].try_into().ok()?) as u64;
        let mut sig = [0u8; 6];
        file.seek(SeekFrom::Start(pe)).ok()?;
        file.read_exact(&mut sig).ok()?;
        if &sig[..4] != b"PE\0\0" {
            return None;
        }
        return known(word(&sig[4..]));
    }
    object_machine(&magic[..n])
}

fn sniff_pe_kind(args: &[impl AsRef<std::ffi::OsStr>]) -> Option<CoffKind> {
    // AArch64 MinGW collect2 passes no `-m` emulation (the BFD linker
    // binary defaults to it), and MSVC link.exe never does. Fall back
    // to the machine type of the first PE/COFF input file.
    for arg in args.iter().skip(1) {
        if arg.as_ref().as_encoded_bytes().starts_with(b"-") {
            continue;
        }
        if let Some(kind) = peek_pe_machine(Path::new(arg.as_ref())).and_then(pe_kind_of_machine) {
            return Some(kind);
        }
    }
    None
}

#[cfg(not(feature = "coff-aarch64"))]
fn no_coff_aarch64() -> ! {
    eprintln!("mold: rebuild mold with the coff-aarch64 feature to link PE/COFF files");
    std::process::exit(1);
}

#[cfg(not(feature = "coff-x86_64"))]
fn no_coff() -> ! {
    eprintln!("mold: rebuild mold with the coff-x86_64 feature to link PE/COFF files");
    std::process::exit(1);
}

fn main() {
    let mut args: Vec<_> = std::env::args_os().collect();
    let name = args.first().and_then(|s| Path::new(s).file_name()).unwrap_or_default();
    let name = name.as_encoded_bytes();

    // clang on macOS looks for ld64.mold when given -fuse-ld=mold.
    if name == b"ld64" || name.starts_with(b"ld64.") {
        let archs = MACHO_TARGETS.iter().map(|&(name, _)| name);
        let link = |target: &str, parsed| link_fn(MACHO_TARGETS, target)(parsed);
        mold_macho::driver::main(args, archs, link);
        std::process::exit(0);
    }

    // MSBuild invokes link.exe and lib.exe separately. Accept the names
    // mold-link and mold-lib too so we can install them alongside MSVC.
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(b".exe").unwrap_or(&name);
    let name = name.strip_prefix(b"mold-").unwrap_or(name);
    if matches!(name, b"link" | b"lib") {
        if name == b"lib" {
            args.insert(1, "/lib".into());
        }
        // MSVC tools never pass an emulation name. Sniff the first
        // input's machine type so ARM64 MSVC links reach the AArch64
        // frontend; default to x86-64 when nothing is sniffable.
        if sniff_pe_kind(&args) == Some(CoffKind::Arm64) {
            #[cfg(feature = "coff-aarch64")]
            return mold_coff_aarch64::link(&args);
            #[cfg(not(feature = "coff-aarch64"))]
            no_coff_aarch64();
        }
        #[cfg(feature = "coff-x86_64")]
        return mold_coff_x86_64::link(&args);
        #[cfg(not(feature = "coff-x86_64"))]
        no_coff();
    }

    let mingw = matches!(name, b"mingw" | b"x86_64-w64-mingw32-ld" | b"aarch64-w64-mingw32-ld")
        || cfg!(windows) && matches!(name, b"ld" | b"ld.mold");

    // Arguments after -run belong to the command being run.
    if !mingw && args.get(1).is_some_and(|s| s == "-run" || s == "--run") {
        mold_elf::run::process_run_subcommand(&args);
    }

    // GCC may put even the emulation name in a response file.
    let args = mold_common::response_file::expand_response_files(args, false);
    let coff_kind =
        emulation_pe_kind(&args).or_else(|| argv0_pe_kind(name)).or_else(|| sniff_pe_kind(&args));
    if mingw || coff_kind.is_some() {
        match coff_kind {
            #[cfg(feature = "coff-aarch64")]
            Some(CoffKind::Arm64) => return mold_coff_aarch64::link_mingw(args),
            #[cfg(not(feature = "coff-aarch64"))]
            Some(CoffKind::Arm64) => no_coff_aarch64(),
            _ => {
                #[cfg(feature = "coff-x86_64")]
                return mold_coff_x86_64::link_mingw(args);
                #[cfg(not(feature = "coff-x86_64"))]
                no_coff();
            }
        }
    }

    let Some(&(initial_target, _)) = ELF_TARGETS.first() else {
        eprintln!("mold: no targets enabled; rebuild mold with the appropriate target support");
        std::process::exit(1);
    };
    let link = |target: &str, cmdline| link_fn(ELF_TARGETS, target)(cmdline);
    mold_elf::driver::main(args.into(), initial_target, link);
    std::process::exit(0);
}
