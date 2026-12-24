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

/// collect2 may pass every linker argument in a single @response
/// file (it does so for the LTO plugin claim pass), hiding the
/// `-m i386pep` emulation from the argv scan above. Peek into the
/// response file for the emulation name as a token.
fn response_file_is_pe(arg: &std::ffi::OsStr) -> bool {
    let bytes = arg.as_encoded_bytes();
    let Some(path) = bytes.strip_prefix(b"@") else { return false };
    let path = path.strip_prefix(b"\"").and_then(|p| p.strip_suffix(b"\"")).unwrap_or(path);
    // SAFETY: path is a prefix/suffix-trimmed slice of an OsStr's
    // bytes, trimmed only at ASCII boundaries.
    let path = Path::new(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(path) });
    let Ok(data) = std::fs::read(path) else { return false };
    [b"i386pep".as_slice(), b"i386pe".as_slice()].iter().any(|needle| {
        data.windows(needle.len()).enumerate().any(|(i, w)| {
            w == *needle
                && (i == 0
                    || matches!(data[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'm' | b'"'))
        })
    })
}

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

    // A MinGW toolchain invokes the linker as, e.g.,
    // x86_64-w64-mingw32-ld, and both GCC (-fuse-ld=mold, which looks
    // for ld.mold) and Clang pass the PE emulation as -m i386pep. Use
    // the GNU-style frontend for either signal.
    {
        let lower = name.to_ascii_lowercase();
        let stem = lower.strip_suffix(b".exe").unwrap_or(&lower);
        let mingw_name = stem.windows(5).any(|w| w == b"mingw");
        let pe_emulation = args.windows(2).any(|w| {
            w[0].as_encoded_bytes() == b"-m"
                && matches!(w[1].as_encoded_bytes(), b"i386pep" | b"i386pe")
        }) || args.iter().any(|arg| {
            matches!(
                arg.as_encoded_bytes(),
                b"-mi386pep"
                    | b"-mi386pe"
                    | b"--m=i386pep"
                    | b"-m=i386pep"
                    | b"--m=i386pe"
                    | b"-m=i386pe"
            )
        }) || args.iter().any(|arg| response_file_is_pe(arg));
        if mingw_name || pe_emulation {
            #[cfg(feature = "coff-x86_64")]
            return mold_coff_x86_64::link_mingw(args);
            #[cfg(not(feature = "coff-x86_64"))]
            {
                eprintln!("mold: rebuild mold with the coff-x86_64 feature to link PE/COFF files");
                std::process::exit(1);
            }
        }
    }

    // MSBuild invokes link.exe and lib.exe separately. Accept the names
    // mold-link and mold-lib too so we can install them alongside MSVC.
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(b".exe").unwrap_or(&name);
    let name = name.strip_prefix(b"mold-").unwrap_or(name);
    if name == b"link" || name == b"lib" {
        if name == b"lib" {
            args.insert(1, "/lib".into());
        }
        #[cfg(feature = "coff-x86_64")]
        return mold_coff_x86_64::link(args);
        #[cfg(not(feature = "coff-x86_64"))]
        {
            eprintln!("mold: rebuild mold with the coff-x86_64 feature to link PE/COFF files");
            std::process::exit(1);
        }
    }

    let Some(&(initial_target, _)) = ELF_TARGETS.first() else {
        eprintln!("mold: no targets enabled; rebuild mold with the appropriate target support");
        std::process::exit(1);
    };
    let link = |target: &str, cmdline| link_fn(ELF_TARGETS, target)(cmdline);
    mold_elf::driver::main(args, initial_target, link);
    std::process::exit(0);
}
