//! A --repro archive can be unpacked on a machine without the original
//! build tree or SDK. Run ld64.mold @response.txt in the unpacked directory.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use mold_common::error::strerror;
use mold_common::fatal;
use mold_common::path::{clean_path, path_bytes};
use mold_common::response_file::append_argument;
use mold_common::tar::TarWriter;

use crate::arch::Target;
use crate::cmdline::{Args, VERSION_BANNER};
use crate::context::Context;
use crate::macho::MH_DYLIB;
use crate::mapped_file;

// Redirect reads at the file system boundary. Paths can also come from
// file lists, thin archives and load commands, and an install name must
// keep its original spelling even if it names an input file.
static REPRO_CWD: OnceLock<PathBuf> = OnceLock::new();

pub fn set_cwd(dir: PathBuf) {
    if !dir.is_absolute() || REPRO_CWD.set(dir).is_err() {
        fatal!("invalid --repro-cwd");
    }
}

pub fn is_replay() -> bool {
    REPRO_CWD.get().is_some()
}

fn archive_path(cwd: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::from("root");
    for component in clean_path(&cwd.join(path)).components() {
        if let Component::Normal(name) = component {
            out.push(name);
        }
    }
    out
}

pub fn input_path(path: &Path) -> Cow<'_, Path> {
    match REPRO_CWD.get() {
        Some(cwd) => Cow::Owned(archive_path(cwd, path)),
        None => Cow::Borrowed(path),
    }
}

pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    match REPRO_CWD.get() {
        Some(cwd) => Ok(clean_path(&cwd.join(path))),
        None => std::fs::canonicalize(path),
    }
}

fn current_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|e| fatal!("cannot get current directory: {}", strerror(&e)))
}

pub fn response_file(
    args: &Args,
    cmdline: &[Cow<'_, OsStr>],
    omit: &[usize],
    outputs: &[usize],
) -> Vec<u8> {
    let mut out = b"--repro-cwd\n".to_vec();
    append_argument(&mut out, path_bytes(&current_dir()));
    for (i, arg) in cmdline.iter().enumerate().skip(1) {
        if omit.contains(&i) {
            continue;
        }
        if outputs.contains(&i) {
            let name = Path::new(arg).file_name().unwrap_or_default();
            append_argument(&mut out, path_bytes(&Path::new(".").join(name)));
        } else {
            append_argument(&mut out, arg.as_encoded_bytes());
        }
    }
    // Rewriting -o must not change a dylib's implicit install name.
    if args.output_type == MH_DYLIB && args.install_name.is_none() && args.final_output.is_none() {
        out.extend_from_slice(b"-final_output\n");
        append_argument(&mut out, path_bytes(&args.output));
    }
    out
}

pub fn write<E: Target>(ctx: &Context<E>) {
    let args = &ctx.args;
    let Some(response) = &args.repro else { return };
    let _t = ctx.timer("write_repro_file");
    let mut name = args.output.as_os_str().to_owned();
    name.push(".repro.tar");
    let path = PathBuf::from(name);
    let mut basedir = args.output.file_name().unwrap_or_default().to_owned();
    basedir.push(".repro");
    let mut tar = TarWriter::open(&path, &basedir)
        .unwrap_or_else(|e| fatal!("cannot open {}: {}", path.display(), strerror(&e)));
    let mut append = |name: &Path, data: &[u8]| {
        tar.append(name, data)
            .unwrap_or_else(|e| fatal!("{}: write failed: {}", path.display(), strerror(&e)));
    };
    append(Path::new("response.txt"), response);
    append(Path::new("version.txt"), format!("{}\n", *VERSION_BANNER).as_bytes());

    // The later passes that use these files will diagnose any errors.
    let sections = args.sectcreate.iter().filter_map(|s| s.path.as_ref());
    for path in args.order_files.iter().chain(sections) {
        let _ = mapped_file::read(path);
    }

    let cwd = current_dir();
    let mut files: Vec<_> =
        mapped_file::files().into_iter().map(|mf| (archive_path(&cwd, &mf.name), mf)).collect();
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);
    for (path, mf) in files {
        append(&path, mf.data());
    }
}
