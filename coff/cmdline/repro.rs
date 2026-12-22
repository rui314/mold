//! Save a self-contained link in a tar file. A Windows drive or UNC
//! share becomes a directory inside the archive. All files below it
//! keep their relative positions, including members of thin archives.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use hashbrown::HashSet;
#[cfg(not(windows))]
use mold_common::bytes::os_str;
use mold_common::fatal;
use mold_common::path::clean_path;
use mold_common::tar::TarWriter;

use super::{Args, OutputKind, host_path, option, version_string};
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

pub fn replaying() -> bool {
    ROOT.get().is_some()
}

fn relative(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path)
        .unwrap_or_else(|e| fatal!("{}: cannot get absolute path: {e}", path.display()));
    archive_path(Path::new("files"), &abs).unwrap()
}

fn archive_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    // A Windows path embedded in a .lib or .obj still has its drive
    // letter and backslashes when we replay the link on a Unix host.
    #[cfg(not(windows))]
    {
        let bytes = path.as_os_str().as_encoded_bytes();
        let bytes = bytes.strip_prefix(br"\\?\").unwrap_or(bytes);
        let tail = match bytes {
            [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => {
                out.push((drive.to_ascii_uppercase() as char).to_string());
                Some(&bytes[2..])
            }
            [b'\\', b'\\', ..] | [b'U', b'N', b'C', b'\\', ..] => {
                out.push("UNC");
                Some(bytes.strip_prefix(b"UNC").unwrap_or(bytes))
            }
            _ => None,
        };
        if let Some(tail) = tail {
            let mut tail = tail.to_vec();
            for c in &mut tail {
                if *c == b'\\' {
                    *c = b'/';
                }
            }
            let tail = clean_path(Path::new(os_str(&tail)));
            out.push(tail.strip_prefix("/").unwrap());
            return Some(out);
        }
    }
    if !path.is_absolute() {
        return None;
    }
    for component in clean_path(path).components() {
        match component {
            Component::Normal(name) => out.push(name),
            #[cfg(windows)]
            Component::Prefix(p) => {
                use std::path::Prefix;
                match p.kind() {
                    Prefix::Disk(c) | Prefix::VerbatimDisk(c) => out.push((c as char).to_string()),
                    Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
                        out.push("UNC");
                        out.push(host);
                        out.push(share);
                    }
                    _ => fatal!("{}: unsupported prefix in /repro", path.display()),
                }
            }
            _ => {}
        }
    }
    Some(out)
}

// In a Windows response file a run of backslashes is literal except
// before a quote. This includes the closing quote of the argument.
fn quote(out: &mut Vec<u8>, arg: &[u8]) {
    out.push(b'"');
    let mut slashes = 0;
    for &c in arg {
        if c == b'"' {
            out.extend(std::iter::repeat_n(b'\\', slashes + 1));
        }
        out.push(c);
        slashes = if c == b'\\' { slashes + 1 } else { 0 };
    }
    out.extend(std::iter::repeat_n(b'\\', slashes));
    out.extend_from_slice(b"\"\n");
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
    quote(out, &arg);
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

    // /out may have been inferred from a .def or the first member of
    // an archive. Keep all outputs in the replay directory.
    let import_only = args.output_kind == OutputKind::ImportLibrary;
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
                path_arg(&mut out, prefix, &relative(&host_path(v)));
            }
            (b"out" | b"pdb" | b"implib" | b"map" | b"manifestfile", Some(v)) => {
                let prefix = &arg.as_encoded_bytes()[..arg.len() - v.len()];
                let path = host_path(v);
                let name = path.file_name().unwrap_or_default();
                path_arg(&mut out, prefix, Path::new(name));
            }
            _ => quote(&mut out, arg.as_encoded_bytes()),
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

    // The manifest tool and the PDB writer read these files separately.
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
    use crate::cmdline::response::words;

    #[test]
    fn quoted_arguments() {
        let mut out = Vec::new();
        let args = ["", "foo bar", r"C:\foo bar\", r#"a"b\"c\\"d"#, "a\tb", "資料"];
        for arg in args {
            quote(&mut out, arg.as_bytes());
        }
        assert!(words(&out).eq(args.map(str::as_bytes)));
    }

    #[test]
    fn windows_paths() {
        let root = Path::new("files");
        for (path, name) in [
            (r"c:\work\x.obj", "C/work/x.obj"),
            ("C:/obj/../x.obj", "C/x.obj"),
            (r"\\?\C:\build\x.obj", "C/build/x.obj"),
            (r"\\server\share\dir\x.obj", "UNC/server/share/dir/x.obj"),
        ] {
            assert_eq!(archive_path(root, Path::new(path)).unwrap(), root.join(name));
        }
        assert_eq!(archive_path(root, Path::new("../x.obj")), None);
    }
}
