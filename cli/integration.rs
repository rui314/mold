//! Runs the shell tests of the format the host builds programs for. The
//! Mach-O tests drive Apple's toolchain, which only macOS has, and the ELF
//! tests need a toolchain that makes ELF programs, which macOS lacks. On a
//! non-Mach-O host the BPF tests, which build objects with clang and inspect
//! them with readelf, run alongside the ELF tests.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mold = Path::new(env!("CARGO_BIN_EXE_mold"));
        mold_tests::macho::run(&root.join("tests/macho"), mold)
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Returns the worse of two exit codes, so a failure in either suite
        // fails the whole run.
        let worst = |a: ExitCode, b: ExitCode| {
            if a == ExitCode::SUCCESS {
                b
            } else {
                a
            }
        };

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mold = Path::new(env!("CARGO_BIN_EXE_mold"));
        let elf = mold_tests::elf::run(&root.join("tests/elf"), mold);
        let bpf = mold_tests::bpf::run(&root.join("tests/bpf"), mold);
        worst(elf, bpf)
    }
}
