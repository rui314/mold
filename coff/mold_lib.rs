//! COFF static libraries and GNU thin archives. A thin member keeps its
//! original size in the header but has no body. The linker opens it by
//! name relative to the archive, so even short names go in the name table.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use hashbrown::HashSet;
use mold_common::archive_file::member_header;
use mold_common::output_file::{OutputFile, split_at_offsets};
use mold_common::path::clean_path;
use mold_common::perf::Timers;
use mold_common::{error, fatal, out};
use rayon::prelude::*;

use crate::cmdline::{self, Export, host_path, option};
use crate::coff::{FileType, get_file_type};
use crate::{driver, reader, writer};

const HELP: &str = "Usage: mold-lib [options] file...

  /?                     Show this help
  --version              Show version information
  @FILE                  Read options and inputs from FILE
  /out:FILE              Write the library to FILE
  /libpath:DIR           Search DIR for inputs
  /llvmlibthin           Store paths to the objects in a thin archive
  /llvmlibempty          Allow an empty library
  /def:FILE              Create an import library from FILE
  /export:NAME[=SYMBOL]  Add an export to the import library
  /threads:N             Use N threads
  /time                  Print timing information";

#[derive(Default)]
struct Args {
    inputs: Vec<PathBuf>,
    libpaths: Vec<PathBuf>,
    output: PathBuf,
    thin: bool,
    def: Option<PathBuf>,
    exports: Vec<Export>,
    threads: Option<usize>,
    perf: bool,
}

pub fn main(argv: &[OsString]) {
    run(&cmdline::expand_args(&argv[1..]));
}

pub(crate) fn run(argv: &[OsString]) {
    let args = parse_args(argv).unwrap_or_else(|e| fatal!("{e}"));
    let timers = if args.perf { Timers::new() } else { Timers::disabled() };
    let all = timers.start("all");
    let mut threads = args.threads.unwrap_or_else(driver::default_thread_count);
    if args.thin {
        // A build often starts many librarians in parallel, each with
        // just a handful of inputs.
        threads = threads.min(args.inputs.len().max(1));
    }
    driver::init(threads);
    if let Some(path) = &args.def {
        let _t = timers.start("write_import_library");
        write_import_library(&args, path).unwrap_or_else(|e| fatal!("{e}"));
    } else {
        let _t = timers.start("write_archive");
        write_archive(&args).unwrap_or_else(|e| fatal!("{e}"));
    }
    mold_common::jobs::release_global_lock();
    mold_common::mapped_file::drop_mappings();
    drop(all);
    timers.print(&mut std::io::stdout());
    error::exit_after_cleanup(0)
}

fn parse_args(argv: &[OsString]) -> Result<Args, String> {
    let mut args = Args::default();
    let mut empty = false;
    let mut use_env = true;
    let mut positional = false;
    for arg in argv {
        if !positional && arg == "--" {
            positional = true;
            continue;
        }
        let Some((key, raw)) = (if positional { None } else { option(arg) }) else {
            args.inputs.push(host_path(arg.as_encoded_bytes()));
            continue;
        };
        let key = key.to_ascii_lowercase();
        let key = key.as_slice();
        let value = || {
            raw.filter(|s| !s.is_empty())
                .ok_or_else(|| format!("{}: missing argument", arg.to_string_lossy()))
        };
        let text =
            || std::str::from_utf8(value()?).map_err(|_| "invalid UTF-8 in option".to_string());
        match key {
            b"?" | b"??" | b"help" => {
                out!("{HELP}");
                std::process::exit(0);
            }
            b"version" | b"v" if raw.is_none() => {
                out!("mold-lib {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            b"out" => args.output = host_path(value()?),
            b"libpath" => args.libpaths.push(host_path(value()?)),
            b"llvmlibthin" if raw.is_none() => args.thin = true,
            b"llvmlibempty" if raw.is_none() => empty = true,
            b"lldignoreenv" if raw.is_none() => use_env = false,
            b"def" => args.def = Some(host_path(value()?)),
            b"export" => args.exports.push(Export::parse(text()?)?),
            b"threads" | b"thread-count" => args.threads = Some(cmdline::thread_count(text()?)?),
            b"no-threads" => args.threads = Some(1),
            b"time" | b"perf" => args.perf = true,
            b"machine" => cmdline::check_machine(text()?)?,
            b"wx" => error::set_fatal_warnings(cmdline::boolean(raw.map(|_| text()).transpose()?)?),
            b"lib" | b"nologo" | b"ltcg" | b"brepro" if raw.is_none() => (),
            b"ignore" | b"errorreport" => (),
            _ => return Err(format!("unsupported option {}", arg.to_string_lossy())),
        }
    }
    if args.def.is_some() {
        if !args.inputs.is_empty() {
            return Err("/lib cannot combine object files with /def".into());
        }
    } else {
        if !args.exports.is_empty() {
            return Err("/export requires /def".into());
        }
        if args.inputs.is_empty() {
            if !empty {
                return Err("no input files".into());
            }
            if args.output.as_os_str().is_empty() {
                return Err("an empty library requires /out".into());
            }
        }
    }
    if use_env {
        cmdline::add_libpaths(&mut args.libpaths);
    }
    Ok(args)
}

fn write_import_library(args: &Args, path: &Path) -> Result<(), String> {
    // /out selects the library file. LIBRARY in the .def changes only
    // the DLL name stored in the short imports.
    let name = Path::new(path.file_name().ok_or("cannot infer DLL name")?);
    let mut def = cmdline::Args::new();
    def.output = name.with_extension("dll");
    def.directives.exports.clone_from(&args.exports);
    cmdline::read_def_file(path, &mut def)?;
    let output = if args.output.as_os_str().is_empty() {
        name.with_extension("lib")
    } else {
        args.output.clone()
    };
    writer::exports(&def).write_implib(&output).map_err(|e| format!("{}: {e}", output.display()))
}

fn write_archive(args: &Args) -> Result<(), String> {
    let thin = args.thin;
    let files: Vec<_> =
        args.inputs.par_iter().map(|p| reader::open(&args.libpaths, p, false)).collect();

    // lib.exe ignores repeated command-line paths but keeps all the
    // members of an input library, even if their names coincide.
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    for file in files {
        if !seen.insert(file.name) {
            continue;
        }
        match get_file_type(file.data) {
            FileType::Archive if thin => {
                return Err(format!("{file}: cannot reference embedded objects in a thin archive"));
            }
            FileType::Archive | FileType::ThinArchive => {
                members.par_extend(file.members());
            }
            _ => members.push(file),
        }
    }

    let output = if args.output.as_os_str().is_empty() {
        let first = members.first().ok_or("cannot infer output name for an empty archive")?;
        first.path().with_extension("lib")
    } else {
        args.output.clone()
    };

    // MSVC stores members in reverse command-line order. When several
    // objects define the same symbol, the first one stored wins.
    members.reverse();

    // mold reads the members directly and never consults an archive
    // symbol index. This also lets us archive bitcode without LLVM.
    let mut longnames = Vec::new();
    let mut headers = Vec::with_capacity(members.len());
    let mut offsets = Vec::with_capacity(members.len());
    let mut size = 0;
    let base = if thin {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let path = clean_path(&cwd.join(&output));
        let dir = path.parent().ok_or("invalid output path")?;
        Some((cwd, dir.to_owned()))
    } else {
        None
    };
    for file in &members {
        let len = file.data.len();
        if len as u64 > 9_999_999_999 {
            return Err(format!("{file}: archive member is too large"));
        }
        let header = if thin || file.name.len() >= 16 || file.name.contains(&b'/') {
            let offset = longnames.len();
            if let Some((cwd, dir)) = &base {
                longnames.extend_from_slice(&relative_path(cwd, dir, file.path()));
            } else {
                longnames.extend_from_slice(file.name);
            }
            longnames.extend_from_slice(b"/\n");
            member_header(format!("/{offset}").as_bytes(), len)
        } else {
            let mut header = member_header(file.name, len);
            header[file.name.len()] = b'/';
            header
        };
        headers.push(header);
        offsets.push(size);
        size += 60;
        if !thin {
            size += (len as u64).next_multiple_of(2);
        }
    }

    let mut head = if thin { b"!<thin>\n" } else { b"!<arch>\n" }.to_vec();
    if !longnames.is_empty() {
        if !longnames.len().is_multiple_of(2) {
            longnames.push(b'\n');
        }
        head.extend_from_slice(&member_header(b"//", longnames.len()));
        head.extend_from_slice(&longnames);
    }
    let mut out = OutputFile::open(&output, head.len() as u64 + size, 0o666, false, true);
    let (buf, body) = out.buf().split_at_mut(head.len());
    buf.copy_from_slice(&head);
    split_at_offsets(body, &offsets).into_par_iter().zip(headers).zip(members).for_each(
        |((buf, header), file)| {
            let (buf, data) = buf.split_at_mut(60);
            buf.copy_from_slice(&header);
            if !thin {
                data[..file.data.len()].copy_from_slice(file.data);
                if data.len() != file.data.len() {
                    data[file.data.len()] = b'\n';
                }
            }
        },
    );
    out.close();
    Ok(())
}

// Keep absolute paths absolute. Rebase relative paths without requiring
// the output file to exist yet or resolving symbolic links.
fn relative_path(cwd: &Path, dir: &Path, path: &Path) -> Vec<u8> {
    let mut target = clean_path(&cwd.join(path));
    if path.is_relative() {
        let common = dir.components().zip(target.components()).take_while(|(a, b)| a == b).count();
        if common > 0 {
            let mut rel = PathBuf::new();
            for _ in dir.components().skip(common) {
                rel.push("..");
            }
            rel.extend(target.components().skip(common));
            target = rel;
        }
    }
    let mut name = target.into_os_string().into_encoded_bytes();
    if cfg!(windows) {
        for c in &mut name {
            if *c == b'\\' {
                *c = b'/';
            }
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(argv: &[&str]) -> Result<Args, String> {
        parse_args(&argv.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn archive() {
        let a = options(&["dir/a.obj", "b.obj"]).unwrap();
        assert!(!a.thin);
        let b = options(&["/LLVMLIBTHIN", "/lib", "/out:test.lib", "a.obj"]).unwrap();
        assert!(b.thin);
        assert_eq!(b.output, Path::new("test.lib"));
        assert!(options(&["/llvmlibempty", "/out:test.lib"]).is_ok());
        assert!(options(&["/llvmlibempty"]).is_err());
        assert!(options(&["/lib", "/dll", "a.obj"]).is_err());
        assert!(options(&["/def:a.def", "a.obj"]).is_err());
        assert!(options(&["/repro", "a.obj"]).is_err());
    }
}
