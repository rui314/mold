//! The BPF tests. BPF programs run in the kernel, not under a user-mode
//! emulator, so there is no cross compiler or QEMU for them: the scripts build
//! objects with clang (or bpf-none-gcc) and inspect the link with readelf, and
//! mold auto-detects the object's endianness. Only the target-specific
//! arch-bpf-* / arch-bpfbe-* scripts run; the generic tests, which execute the
//! linked program, cannot.

use std::path::Path;
use std::process::ExitCode;

use crate::{
    Mode, Options, Target, fail, make_jobs, parse_options, prepare_work_dir, print_inventory,
    print_summary, run_jobs, selected_scripts,
};

/// The BPF targets. Both are little- and big-endian ELF64 BPF; the scripts
/// select the byte order themselves with clang -target bpf/bpfeb.
const TARGETS: &[&str] = &["bpf", "bpfbe"];

/// A target. BPF needs neither QEMU nor a cross compiler, so there is only a
/// machine name and no triple.
fn target(machine: &str, cpu: Option<&str>) -> Target {
    let label = match cpu {
        Some(cpu) => format!("{machine}-{cpu}"),
        None => machine.to_owned(),
    };
    Target {
        label,
        arch: Some(machine.to_owned()),
        env: vec![
            ("MACHINE", Some(machine.to_owned())),
            ("CPU", cpu.map(str::to_owned)),
        ],
    }
}

fn command_exists(command: &str) -> bool {
    let path = Path::new(command);
    if path.components().count() > 1 {
        return path.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(command).is_file()))
}

fn selected_targets(options: &Options) -> (Vec<Target>, Vec<String>) {
    match &options.mode {
        Mode::Native => {
            // There is no native BPF; the host never runs BPF directly, so the
            // native selection is empty.
            (Vec::new(), TARGETS.iter().map(|s| (*s).to_owned()).collect())
        }
        Mode::Default | Mode::All => {
            // BPF objects are built with clang and inspected, not executed, so
            // a clang that can target BPF is all that is needed for any host.
            let mut targets = Vec::new();
            let mut unavailable = Vec::new();
            for machine in TARGETS {
                if command_exists("clang") {
                    targets.push(target(machine, None));
                } else {
                    unavailable.push((*machine).to_owned());
                }
            }
            (targets, unavailable)
        }
        Mode::Triple(triple) => {
            let machine = match triple.split('-').next().unwrap_or(triple) {
                "bpfel" | "bpf" => "bpf",
                "bpfeb" | "bpfbe" => "bpfbe",
                // Not a BPF triple; this suite has nothing to run for it.
                _ => return (Vec::new(), Vec::new()),
            };
            (vec![target(machine, options.cpu.as_deref())], Vec::new())
        }
    }
}

/// Runs the BPF test scripts in `cases_dir` with the linker at `mold`.
/// Command line arguments are substring patterns selecting a subset of tests.
pub fn run(cases_dir: &Path, mold: &Path) -> ExitCode {
    let options = parse_options();
    let work_dir = prepare_work_dir(mold).unwrap_or_else(|err| fail(err));
    let (targets, unavailable) = selected_targets(&options);
    let scripts = selected_scripts(cases_dir, &options.patterns).unwrap_or_else(|err| fail(err));
    if options.list {
        return print_inventory(&scripts, &work_dir, targets, &unavailable);
    }
    if !unavailable.is_empty() {
        eprintln!("skipping targets without clang: {}", unavailable.join(", "));
    }
    // The scripts invoke `./mold`, and prepare_work_dir drops a `mold` symlink
    // into work_dir, so the tests run with work_dir as the working directory.
    let jobs = make_jobs(&scripts, &work_dir, targets, true).unwrap_or_else(|err| fail(err));
    print_summary(&run_jobs(&work_dir, jobs, &options))
}
