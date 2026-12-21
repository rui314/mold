//! Run the scripts for the host toolchain and executable format.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    let (cases, run) = ("tests/coff", mold_tests::coff::run);
    #[cfg(target_os = "macos")]
    let (cases, run) = ("tests/macho", mold_tests::macho::run);
    #[cfg(not(any(windows, target_os = "macos")))]
    let (cases, run) = ("tests/elf", mold_tests::elf::run);

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    run(&root.join(cases), Path::new(env!("CARGO_BIN_EXE_mold")))
}
