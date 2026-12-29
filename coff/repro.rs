//! Save a self-contained link in a tar file. A Windows drive or UNC
//! share becomes a directory inside the archive. All files below it
//! keep their relative positions, including members of thin archives.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use hashbrown::HashSet;
use mold_common::bytes::os_str;
use mold_common::fatal;
use mold_common::path::clean_path;
use mold_common::tar::TarWriter;

use crate::cmdline::{Args, append_argument, option, version_string};
use crate::input_files::Input;

struct Archive {
    path: PathBuf,
    tar: TarWriter,
    seen: HashSet<PathBuf>,
}

// Like the ELF file pool, collect inputs as we open them. The order
// in which workers find thin members and type servers is arbitrary, so
// write each batch in path order after the parallel read has finished.
#[derive(Default)]
struct Capture {
    files: BTreeMap<PathBuf, &'static [u8]>,
    archive: Option<Archive>,
}

static CAPTURE: OnceLock<Mutex<Capture>> = OnceLock::new();
static ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn init(capture: bool, root: Option<PathBuf>) {
    if capture {
        CAPTURE.get_or_init(Default::default);
    }
    if let Some(path) = root {
        ROOT.set(path).unwrap();
    }
}

pub fn record(path: &Path, data: &'static [u8]) {
    if let Some(state) = CAPTURE.get() {
        let name = relative(path);
        state.lock().unwrap().files.insert(name, data);
    }
}

// Keep the original GUID-based name for the first PDB. If several
// paths have the same GUID, distinguish them in input order, before
// any worker opens the files.
fn type_server(root: &Path, (guid, index): ([u8; 16], usize)) -> PathBuf {
    let id = u128::from_be_bytes(guid);
    if index == 0 {
        root.join(format!("pdb/{id:032x}.pdb"))
    } else {
        root.join(format!("pdb/{id:032x}-{index}.pdb"))
    }
}

pub fn record_type_server(key: ([u8; 16], usize), data: &'static [u8]) {
    if let Some(state) = CAPTURE.get() {
        let path = type_server(Path::new("files"), key);
        state.lock().unwrap().files.insert(path, data);
    }
}

pub fn type_server_path(key: ([u8; 16], usize)) -> Option<PathBuf> {
    Some(type_server(ROOT.get()?, key))
}

pub fn flush() {
    if let Some(state) = CAPTURE.get() {
        let mut state = state.lock().unwrap();
        let files = std::mem::take(&mut state.files);
        let ar = state.archive.as_mut().unwrap();
        for (name, data) in files {
            if ar.seen.insert(name.clone()) {
                ar.append(&name, data);
            }
        }
    }
}

// Paths in the command line can be rewritten in response.txt. Absolute
// paths *inside* a thin archive or an object's .drectve must instead
// be redirected when the linker reads them.
pub fn rooted(path: &Path) -> Option<PathBuf> {
    let root = ROOT.get()?;
    archive_path(root, path)
}

pub fn is_replaying() -> bool {
    ROOT.get().is_some()
}

fn relative(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path)
        .unwrap_or_else(|e| fatal!("{}: cannot get absolute path: {e}", path.display()));
    archive_path(Path::new("files"), &abs).unwrap()
}

// An absolute name in a .lib or .obj uses the path syntax of the
// original build, even if we replay the link elsewhere.
fn archive_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    let bytes = path.as_os_str().as_encoded_bytes();
    let sep = |&c: &u8| matches!(c, b'/' | b'\\');

    // Resolve ".." within the drive or share before appending to out.
    let mut tail = PathBuf::from("/");
    if let [drive, b':', b'/' | b'\\', rest @ ..] = bytes.strip_prefix(br"\\?\").unwrap_or(bytes)
        && drive.is_ascii_alphabetic()
    {
        out.push((drive.to_ascii_uppercase() as char).to_string());
        tail.extend(rest.split(sep).map(os_str));
    } else if let Some(unc) = bytes
        .strip_prefix(br"\\?\UNC\")
        .or_else(|| bytes.strip_prefix(br"\\"))
        .or_else(|| bytes.strip_prefix(b"//"))
    {
        let mut parts = unc.split(sep).map(os_str);
        out.push("UNC");
        out.push(parts.next()?);
        out.push(parts.next()?);
        tail.extend(parts);
    } else {
        tail.push(path.strip_prefix("/").ok()?);
    }
    out.push(clean_path(&tail).strip_prefix("/").ok()?);
    Some(out)
}

fn path_arg(out: &mut Vec<u8>, prefix: &[u8], path: &Path) {
    let mut arg = prefix.to_vec();
    let start = arg.len();
    arg.extend_from_slice(path.as_os_str().as_encoded_bytes());
    if cfg!(windows) {
        for c in &mut arg[start..] {
            if *c == b'\\' {
                *c = b'/';
            }
        }
    }
    append_argument(out, &arg);
}

fn response(
    args: &Args,
    argv: &[OsString],
    output: &Path,
    mut inputs: impl Iterator<Item = Input>,
) -> Vec<u8> {
    // LINK and _LINK_ have already been expanded. Include the original
    // search path (including LIB) for /defaultlib in .drectve sections.
    let mut out = b"/lldignoreenv\n--repro-root=files\n".to_vec();
    for dir in std::iter::once(Path::new(".")).chain(args.libpaths.iter().map(PathBuf::as_path)) {
        path_arg(&mut out, b"/libpath:", &relative(dir));
    }

    // Keep all outputs in the replay directory.
    let import_only = args.implib_only;
    let prefix: &[u8] = if import_only { b"/implib:" } else { b"/out:" };
    let name = output
        .file_name()
        .unwrap_or_else(|| fatal!("invalid output filename: {}", output.display()));
    path_arg(&mut out, prefix, Path::new(name));

    let mut positional = false;
    for arg in argv {
        if !positional && arg == "--" {
            positional = true;
            continue;
        }
        let opt = if positional { None } else { option(arg) };
        let Some((key, value)) = opt else {
            path_arg(&mut out, b"", &relative(inputs.next().unwrap().path()));
            continue;
        };
        let key = key.to_ascii_lowercase();
        match (key.as_slice(), value) {
            (b"repro" | b"repro-root" | b"libpath" | b"lldignoreenv" | b"lldltocache", _) => {}
            (b"out", _) if !import_only => {}
            (b"implib", _) if import_only => {}
            (b"wholearchive", Some(_)) => {
                path_arg(&mut out, b"/wholearchive:", &relative(inputs.next().unwrap().path()));
            }
            (b"def" | b"manifestinput" | b"natvis", Some(v)) => {
                let prefix = &arg.as_encoded_bytes()[..arg.len() - v.len()];
                path_arg(&mut out, prefix, &relative(Path::new(os_str(v))));
            }
            (b"out" | b"pdb" | b"implib" | b"map" | b"manifestfile", Some(v)) => {
                let prefix = &arg.as_encoded_bytes()[..arg.len() - v.len()];
                let name = Path::new(os_str(v)).file_name().unwrap_or_default();
                path_arg(&mut out, prefix, Path::new(name));
            }
            _ => append_argument(&mut out, arg.as_encoded_bytes()),
        }
    }
    assert!(inputs.next().is_none());
    out
}

impl Archive {
    fn append(&mut self, path: &Path, data: &[u8]) {
        self.tar.append(path, data).unwrap_or_else(|e| {
            fatal!("{}: cannot archive {}: {e}", self.path.display(), path.display());
        });
    }
}

pub fn start(args: &Args, output: &Path, files: impl Iterator<Item = Input>) {
    let Some(argv) = &args.repro else { return };
    let mut path = output.as_os_str().to_owned();
    path.push(".repro.tar");
    let path = PathBuf::from(path);
    let base = path.file_stem().unwrap();
    let tar = TarWriter::open(&path, base)
        .unwrap_or_else(|e| fatal!("cannot open {}: {e}", path.display()));
    let mut ar = Archive { path, tar, seen: HashSet::new() };
    ar.append(Path::new("response.txt"), &response(args, argv, output, files));
    ar.append(Path::new("version.txt"), format!("{}\n", version_string()).as_bytes());

    // Include auxiliary inputs even if the link fails before we use them.
    for path in args.manifest_inputs.iter().chain(&args.natvis) {
        if let Ok(data) = crate::input_files::read(path) {
            record(path, data);
        }
    }
    CAPTURE.get().unwrap().lock().unwrap().archive = Some(ar);
    flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_paths() {
        let root = Path::new("files");
        for (path, name) in [
            (r"c:\work\x.obj", "C/work/x.obj"),
            ("C:/obj/../x.obj", "C/x.obj"),
            (r"\\?\C:\build\x.obj", "C/build/x.obj"),
            (r"\\server\share\dir\x.obj", "UNC/server/share/dir/x.obj"),
            ("//server/share/x.obj", "UNC/server/share/x.obj"),
            (r"\\?\UNC\server\share\..\x.obj", "UNC/server/share/x.obj"),
            (r"C:\..\x.obj", "C/x.obj"),
            ("/work/dir/../x.obj", "work/x.obj"),
        ] {
            assert_eq!(archive_path(root, Path::new(path)).unwrap(), root.join(name));
        }
        assert_eq!(archive_path(root, Path::new("../x.obj")), None);
    }
}
