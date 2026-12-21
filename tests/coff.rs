//! Native x86-64 Windows tests. The MSVC developer shell supplies the
//! compiler, SDK and library search paths inherited by each script.

use std::path::Path;
use std::process::{Command, ExitCode};

use crate::{
    Target, fail, make_jobs, parse_options, prepare_work_dir, print_inventory, print_summary,
    run_jobs, selected_scripts,
};

pub(super) fn powershell(script: &Path) -> Command {
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned", "-File"]);
    cmd.arg(script);
    cmd
}

pub fn run(dir: &Path, mold: &Path) -> ExitCode {
    let options = parse_options();
    let mut tests = selected_scripts(dir, &options.patterns).unwrap_or_else(|err| fail(err));
    tests.retain(|(name, _)| name != "common");
    let work_dir = prepare_work_dir(mold).unwrap_or_else(|err| fail(err));
    let targets = vec![Target {
        label: "x86_64-pc-windows-msvc".to_owned(),
        arch: None,
        // Keep the SDK paths, but let each test supply its own compiler
        // and linker options, including those set by lib-env.ps1.
        env: vec![
            ("mold", Some(work_dir.join("mold-link.exe").display().to_string())),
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
