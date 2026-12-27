//! Native Windows tests. The MSVC developer shell supplies the
//! compiler and SDK for PowerShell tests. MSYS2 supplies Bash and
//! GCC for the MinGW tests.

use std::path::Path;
use std::process::{Command, ExitCode};

use crate::{
    Mode, Target, fail, make_jobs, parse_options, prepare_work_dir, print_inventory, print_summary,
    run_jobs, selected_scripts,
};

pub(super) fn command(script: &Path) -> Command {
    if script.extension().is_some_and(|s| s == "sh") {
        let mut cmd = Command::new("bash");
        // Rust searches an explicit child PATH before System32, but an
        // inherited PATH after it. Prefer MSYS2's bash.exe over WSL's.
        cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default());
        cmd.arg(script);
        return cmd;
    }
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned", "-File"]);
    cmd.arg(script);
    cmd
}

pub fn run(dir: &Path, mold: &Path) -> ExitCode {
    const X86: &str = "i686-pc-windows-msvc";
    const X64: &str = "x86_64-pc-windows-msvc";
    const ARM64: &str = "aarch64-pc-windows-msvc";

    // cl.exe targets the architecture selected in the developer shell.
    let msvc = match std::env::var("VSCMD_ARG_TGT_ARCH").as_deref() {
        Ok("arm64") => Some(ARM64),
        Ok("x86") => Some(X86),
        Ok("x64") => Some(X64),
        _ => None,
    };
    let options = parse_options();
    let triple = match &options.mode {
        Mode::Triple(t) => t.as_str(),
        _ => msvc.unwrap_or_else(|| fail("run in an MSVC developer shell or specify --triple")),
    };
    let (dir, ext) = match triple {
        X86 | X64 | ARM64 => {
            if let Some(msvc) = msvc
                && triple != msvc
            {
                fail(format!("the MSVC developer shell targets {msvc}, requested {triple}"));
            }
            (dir.to_owned(), "ps1")
        }
        "x86_64-w64-mingw32" => (dir.with_file_name("mingw"), "sh"),
        _ => fail(format!("unsupported Windows target: {triple}")),
    };
    let work_dir = prepare_work_dir(mold).unwrap_or_else(|err| fail(err));
    let mut tests = selected_scripts(&dir, ext, &options.patterns).unwrap_or_else(|err| fail(err));
    tests.retain(|(name, _)| name != "common");
    let targets = vec![Target {
        label: triple.to_owned(),
        arch: Some(triple.split('-').next().unwrap().to_owned()),
        // Keep the SDK paths, but let each test supply its own compiler
        // and linker options, including those set by lib-env.ps1.
        env: vec![
            ("mold", Some(work_dir.join("mold-link.exe").display().to_string())),
            ("TRIPLE", Some(triple.to_owned())),
            ("CL", None),
            ("_CL_", None),
            ("LINK", None),
            ("_LINK_", None),
            ("MOLD_REPRO", None),
        ],
    }];
    if options.list {
        return print_inventory(&tests, &work_dir, targets, &[]);
    }
    let jobs = make_jobs(&tests, &work_dir, targets, true).unwrap_or_else(|err| fail(err));
    print_summary(&run_jobs(&work_dir, jobs, &options))
}
