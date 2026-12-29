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

// Select System explicitly so this crate references malloc and free.
// Otherwise the references come from libstd, too late for --as-needed
// to keep a shared allocator passed to cargo rustc with -l mimalloc.
#[cfg(feature = "system-allocator")]
#[global_allocator]
static GLOBAL: std::alloc::System = std::alloc::System;

type LinkFn = fn(Cmdline) -> Option<&'static str>;
type CoffLinkFn = fn(mold_coff::driver::LinkInput);
type MachoLinkFn = fn(mold_macho::driver::ParsedArgs);

// Each target has its own monomorphized link function. The ELF linker
// starts with the first enabled target and switches to the matching
// function if the inputs are for another target. The Mach-O and COFF
// linkers select the target before calling its link function.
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
    ("ppc64v2le", mold_elf_ppc64v2::link),
    #[cfg(feature = "ppc64v2be")]
    ("ppc64v2be", mold_elf_ppc64v2be::link),
    #[cfg(feature = "ppc32")]
    ("ppc32", mold_elf_ppc32::link),
    #[cfg(feature = "ppc64v1")]
    ("ppc64v1be", mold_elf_ppc64v1::link),
    #[cfg(feature = "s390x")]
    ("s390x", mold_elf_s390x::link),
    #[cfg(feature = "sparc64")]
    ("sparc64", mold_elf_sparc64::link),
    #[cfg(feature = "m68k")]
    ("m68k", mold_elf_m68k::link),
    #[cfg(feature = "mips")]
    ("mips", mold_elf_mips::link),
    #[cfg(feature = "mipsel")]
    ("mipsel", mold_elf_mipsel::link),
    #[cfg(feature = "mips64")]
    ("mips64", mold_elf_mips64::link),
    #[cfg(feature = "mips64el")]
    ("mips64el", mold_elf_mips64el::link),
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

const COFF_TARGETS: &[(&str, CoffLinkFn)] = &[
    #[cfg(feature = "coff-arm64")]
    ("arm64", mold_coff_arm64::link),
    #[cfg(feature = "coff-i386")]
    ("i386", mold_coff_i386::link),
    #[cfg(feature = "coff-x86_64")]
    ("x86_64", mold_coff_x86_64::link),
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

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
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
    let link_coff = |target: &str, input| link_fn(COFF_TARGETS, target)(input);
    match name {
        b"lib" => return mold_coff::mold_lib::main(&args),
        b"link" => return mold_coff::driver::main(&args, link_coff),
        _ => (),
    }

    let mingw = matches!(name, b"mingw" | b"x86_64-w64-mingw32-ld" | b"i686-w64-mingw32-ld");

    // Arguments after -run belong to the command being run.
    if !mingw && args.get(1).is_some_and(|s| s == "-run" || s == "--run") {
        mold_elf::run::process_run_subcommand(&args);
    }

    // GCC may put even the emulation name in a response file.
    let args = mold_common::response_file::expand_response_files(args, false);
    let mut opts = args.windows(2).map(|w| (&*w[0], &*w[1])).take_while(|&(_, s)| s != "--");
    let has_pe_emulation = opts.any(|(prev, s)| {
        matches!(s.as_encoded_bytes(), b"-mi386pep" | b"-mi386pe")
            || prev == "-m" && matches!(s.as_encoded_bytes(), b"i386pep" | b"i386pe")
    });
    if mingw || has_pe_emulation {
        return mold_coff::driver::main_mingw(args, link_coff);
    }

    let Some(&(initial_target, _)) = ELF_TARGETS.first() else {
        eprintln!("mold: no targets enabled; rebuild mold with the appropriate target support");
        std::process::exit(1);
    };
    let link = |target: &str, cmdline| link_fn(ELF_TARGETS, target)(cmdline);
    mold_elf::driver::main(args.into(), initial_target, link);
    std::process::exit(0);
}
