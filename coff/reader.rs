//! File lookup and staging. An archive member is an independent parse
//! job. Its place on the command line and its position in the archive
//! determine its priority even if the jobs finish out of order.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use hashbrown::{HashMap, HashSet};
use mold_common::fatal;
use mold_common::parallel::extend_batches;
use mold_common::symbol_map::Bins;
use mold_common::worker_local::WorkerLocal;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::coff::{FileType, get_file_type};
use crate::context::Context;
use crate::input_files::{FileId, Input, InputFile};
use crate::repro;

fn library_name(path: &Path) -> PathBuf {
    if path.extension().is_none() { path.with_extension("lib") } else { path.to_owned() }
}

/// /nodefaultlib refers to the requested library name, before a search
/// through /libpath. "foo" and "FOO.lib" are interchangeable, but
/// "a/foo.lib" and "b/foo.lib" are different requests.
fn library_key(path: &Path) -> OsString {
    let mut key = library_name(path).into_os_string();
    key.make_ascii_lowercase();
    key
}

/// link.exe ignores repeated object files, while GNU ld processes
/// each occurrence. Use the path found by the library search, so e.g.
/// "foo" and "./foo.obj" denote the same input for link.exe.
/// For /wholearchive, aliases of the same library must also agree on
/// whether to extract its members. Resolve symlinks for these libraries
/// without reopening every object file to canonicalize its path.
fn input_key(args: &Args, path: &Path, ty: FileType) -> Option<PathBuf> {
    let mut key = match ty {
        FileType::Object | FileType::Bitcode if !args.mingw => std::path::absolute(path),
        FileType::Archive | FileType::ThinArchive => path.canonicalize(),
        _ => return None,
    }
    .unwrap_or_else(|_| mold_common::path::clean_path(path));
    if cfg!(windows) {
        key.as_mut_os_str().make_ascii_lowercase();
    }
    Some(key)
}

// Try opening the file directly. On the usual successful path this
// saves a separate file system query for every command line argument.
fn try_open<T>(path: &Path, open: fn(&Path) -> io::Result<T>) -> Option<T> {
    match open(path) {
        Ok(input) => Some(input),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || !path.is_file() => None,
        Err(e) => fatal!("cannot open {}: {e}", path.display()),
    }
}

fn find_file<T>(
    libpaths: &[PathBuf],
    path: &Path,
    search_cwd: bool,
    open: fn(&Path) -> io::Result<T>,
) -> T {
    if search_cwd && let Some(input) = try_open(path, open) {
        return input;
    }
    // During replay, the original working directory is the first
    // /libpath. An intermediate directory in "dir/../a.lib" may have
    // been empty and therefore absent from the archive.
    let join = |dir: &Path| {
        let p = dir.join(path);
        if search_cwd { p } else { mold_common::path::clean_path(&p) }
    };
    for dir in libpaths {
        if let Some(input) = try_open(&join(dir), open) {
            return input;
        }
    }

    // A Windows SDK mounted on a case-sensitive file system may spell
    // a library name differently from the /defaultlib that names it.
    #[cfg(not(windows))]
    if let Some(name) = path.file_name() {
        let cwd = search_cwd.then_some(Path::new("."));
        for dir in cwd.into_iter().chain(libpaths.iter().map(PathBuf::as_path)) {
            if let Some(parent) = join(dir).parent()
                && let Ok(entries) = std::fs::read_dir(parent)
                && let Some(entry) =
                    entries.flatten().find(|e| e.file_name().eq_ignore_ascii_case(name))
                && let Some(input) = try_open(&entry.path(), open)
            {
                return input;
            }
        }
    }
    fatal!("cannot open {}", path.display());
}

// link.exe and lib.exe assume .obj for a positional input. Keep
// accepting literal extensionless Unix paths.
pub(crate) fn find_input<T>(
    libpaths: &[PathBuf],
    path: &Path,
    open: fn(&Path) -> io::Result<T>,
) -> T {
    if path.extension().is_some() {
        return find_file(libpaths, path, true, open);
    }
    #[cfg(not(windows))]
    if let Some(input) = try_open(path, open) {
        return input;
    }
    find_file(libpaths, &path.with_extension("obj"), true, open)
}

fn open(libpaths: &[PathBuf], path: &Path, default: bool) -> Input {
    if !default {
        return find_input(libpaths, path, Input::open);
    }
    let path = library_name(path);
    if let Some(path) = repro::rooted(&path) {
        return find_file(libpaths, &path, true, Input::open);
    }
    find_file(libpaths, &path, !repro::replaying(), Input::open)
}

/// Keep library lookup separate from the parallel parsing pass. The
/// order in which we visit default libraries affects symbol resolution.
#[derive(Default)]
pub struct Reader {
    seen: HashSet<PathBuf>,
    requested: HashSet<OsString>,
    default_index: usize,
}

impl Reader {
    pub fn read_inputs(&mut self, args: &mut Args) -> Vec<InputFile> {
        let paths = std::mem::take(&mut args.inputs);
        let mut files = vec![];
        self.read(args, &mut files, paths, false);
        files
    }

    pub fn read_defaults<E: Target>(&mut self, ctx: &mut Context<E>) -> bool {
        let dirs = &ctx.args.directives;
        if dirs.no_default_libs || dirs.default_libs.len() == self.default_index {
            return false;
        }
        let excluded: HashSet<_> =
            dirs.excluded_libs.iter().map(|s| library_key(Path::new(s))).collect();
        let mut paths = vec![];
        for name in &dirs.default_libs[self.default_index..] {
            let key = library_key(Path::new(name));
            if !excluded.contains(&key) && self.requested.insert(key) {
                paths.push(PathBuf::from(name));
            }
        }
        self.default_index = dirs.default_libs.len();
        let len = ctx.files.len();
        let _t = ctx.timer("read_input_files");
        self.read(&ctx.args, &mut ctx.files, paths, true);
        gather_symbols(ctx, len);
        ctx.files.len() != len
    }

    fn read(
        &mut self,
        args: &Args,
        files: &mut Vec<InputFile>,
        paths: Vec<PathBuf>,
        default: bool,
    ) {
        if paths.is_empty() && (default || args.repro.is_none()) {
            return;
        }
        // Classifying a mapped file can fault in the first page. Do it
        // in the worker that opened the file, along with canonicalizing
        // archive paths. Only duplicate suppression needs input order.
        let opened: Vec<_> = paths
            .par_iter()
            .map(|p| {
                let input = open(&args.libpaths, p, default);
                let ty = get_file_type(input.data);
                (input, ty, input_key(args, input.path(), ty))
            })
            .collect();

        if !default && args.repro.is_some() {
            // The tar stores regular files. Preserve duplicate suppression
            // even if a second name for an archive was a symbolic link.
            let mut aliases = HashMap::new();
            let files = opened.iter().map(|&(input, _, ref key)| match key {
                Some(key) => *aliases.entry(key).or_insert(input),
                None => input,
            });
            repro::start(args, &args.output, files);
        }

        // Each /wholearchive:file also occurs in the list of inputs. Find
        // all such archives before removing duplicates, so an ordinary
        // occurrence earlier on the command line gets the flag as well.
        let mut whole_archives = HashSet::new();
        if !default && !args.whole_archive_files.is_empty() {
            for (path, (_, _, key)) in paths.iter().zip(&opened) {
                if let Some(key) = key
                    && args.whole_archive_files.contains(path)
                {
                    whole_archives.insert(key.clone());
                }
            }
        }

        self.seen.reserve(opened.iter().filter(|(_, _, key)| key.is_some()).count());
        let mut inputs = Vec::with_capacity(opened.len());
        for (input, ty, key) in opened {
            let archive = matches!(ty, FileType::Archive | FileType::ThinArchive);
            // An explicit path such as "sdk/foo.lib" satisfies a later
            // /defaultlib:foo even if sdk isn't on the library search path.
            if archive
                && !default
                && input.path().extension().is_some_and(|s| s.eq_ignore_ascii_case("lib"))
            {
                self.requested.insert(input.path().file_name().unwrap().to_ascii_lowercase());
            }
            let whole =
                args.whole_archive || key.as_ref().is_some_and(|k| whole_archives.contains(k));
            if key.is_none_or(|k| self.seen.insert(k)) {
                inputs.push((input, archive, whole));
            }
        }

        // Expand archives in place in the command line. A worker can
        // open and parse a thin member while the others are still reading
        // archive headers. flat_map preserves both input and member order.
        let jobs = inputs.into_par_iter().flat_map(|(input, archive, whole)| {
            if !archive {
                return rayon::iter::Either::Left(rayon::iter::once((input, true)));
            }
            let members = input
                .members()
                .filter(|member| {
                    !matches!(member.name, b"lib.rmeta" | b"lib.rmeta-link" | b"/<ECSYMBOLS>/")
                })
                .map(move |member| (member, whole));
            rayon::iter::Either::Right(members)
        });

        // Save thin members and default libraries before parsing so
        // even an error in an object can be reproduced.
        if args.repro.is_some() {
            let jobs: Vec<_> = jobs.collect();
            repro::flush();
            parse_headers(args, files, jobs.into_par_iter());
        } else {
            parse_headers(args, files, jobs);
        }
    }
}

/// Use the same symbol table for ordinary inputs, libraries loaded
/// by directives and the object files returned by the LTO backend.
pub fn parse_inputs<E: Target>(
    ctx: &mut Context<E>,
    jobs: impl ParallelIterator<Item = (Input, bool)>,
) {
    let first = ctx.files.len();
    parse_headers(&ctx.args, &mut ctx.files, jobs);
    gather_symbols(ctx, first);
}

fn parse_headers(
    args: &Args,
    files: &mut Vec<InputFile>,
    jobs: impl ParallelIterator<Item = (Input, bool)>,
) {
    let has_gcc_plugin = !args.plugin.as_os_str().is_empty();
    // Give each file a stable slot in input order before borrowing the
    // destinations for its symbol IDs.
    let headers = jobs.flat_map_iter(|(input, whole)| {
        if args.mingw && input.archive.is_none() && input.data.starts_with(b"MZ") {
            let imports =
                crate::mingw::read_dll(input).unwrap_or_else(|err| fatal!("{input}: {err}"));
            return rayon::iter::Either::Left(imports.into_iter());
        }
        let file = InputFile::parse_headers(input, whole, has_gcc_plugin)
            .unwrap_or_else(|err| fatal!("{input}: {err}"));
        rayon::iter::Either::Right(file.into_iter())
    });
    let batches = headers.collect_vec_list();
    // Leave room for /defaultlib so that adding a small library doesn't
    // double the capacity and copy every file on the command line.
    if files.is_empty() {
        let count: usize = batches.iter().map(Vec::len).sum();
        files.reserve(count + count / 16);
    }
    extend_batches(files, batches);
}

pub fn gather_symbols<E: Target>(ctx: &mut Context<E>, first: usize) {
    if first == ctx.files.len() {
        return;
    }

    if !ctx.args.plugin.as_os_str().is_empty() {
        crate::gcc_lto::claim_files(&ctx.args, &mut ctx.files[first..]);
    }
    if ctx.args.mingw {
        ctx.files[first..]
            .par_chunk_by_mut(|a, b| a.input.archive_name() == b.input.archive_name())
            .filter(|files| files[0].input.archive.is_some())
            .for_each(crate::mingw::read_imports);
    }

    // As in ELF, borrow each input slot until the name table fills it.
    let _t = ctx.timers.start("gather_symbols");
    let bins = WorkerLocal::new(Bins::new);
    let weak: Vec<_> = ctx.files[first..]
        .par_iter_mut()
        .enumerate()
        .flat_map_iter(|(i, file)| {
            let input = file.input;
            let id = FileId((first + i) as u32);
            file.register_global_symbols::<E>(id, &mut bins.get())
                .unwrap_or_else(|err| fatal!("{input}: {err}"))
        })
        .collect();

    ctx.symbols.gather(bins.into_values().collect(), weak.len());
    ctx.symbols.add_weak_references(&mut ctx.files, weak);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    #[test]
    fn default_library_names() {
        assert_eq!(library_key(Path::new("foo")), library_key(Path::new("FOO.lib")));
        assert_ne!(library_key(Path::new("a/foo")), library_key(Path::new("b/FOO.LIB")));
        assert_ne!(library_key(Path::new("a/foo.lib")), library_key(Path::new("FOO")));
    }

    #[test]
    fn default_extensions() {
        let root = std::env::temp_dir().join(format!("mold-coff-ext-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let libpaths = [root.clone()];
        let name = Path::new("mold-reader-ext");
        let input = root.join(name);
        let obj = input.with_extension("obj");
        let lib = input.with_extension("lib");
        std::fs::write(&obj, b"object").unwrap();
        std::fs::write(&lib, b"library").unwrap();
        assert_eq!(open(&libpaths, name, false).path(), obj);
        assert_eq!(open(&libpaths, name, true).path(), lib);

        std::fs::write(&input, b"extensionless").unwrap();
        assert_eq!(open(&libpaths, &input, false).path(), if cfg!(windows) { obj } else { input });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_basename_in_two_directories() {
        let root = std::env::temp_dir().join(format!("mold-coff-reader-{}", std::process::id()));
        let a = root.join("a");
        let b = root.join("b");
        let name = Path::new("mold-reader-test.lib");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            // An archive containing a single object with no sections.
            let mut data = b"!<arch>\n".to_vec();
            data.extend_from_slice(
                b"a.obj/          0           0     0     0       20        \x60\n",
            );
            data.extend_from_slice(&crate::coff::IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
            data.extend_from_slice(&[0; 18]);
            std::fs::write(dir.join(name), data).unwrap();
        }

        // Resolve /wholearchive via /libpath and use the position of
        // the first occurrence of the same file to break symbol ties.
        let mut ctx = Context::<X86_64>::new(Args {
            inputs: vec![a.join(".").join(name), b.join(name), name.to_owned()],
            libpaths: vec![a.clone()],
            whole_archive_files: vec![name.to_owned()],
            ..Args::default()
        });
        let mut reader = Reader::default();
        ctx.files = reader.read_inputs(&mut ctx.args);
        assert_eq!(ctx.files.len(), 2);
        assert!(ctx.files[0].alive);
        assert!(!ctx.files[1].alive);

        let mut ctx =
            Context::<X86_64>::new(Args { inputs: vec![b.join(name)], ..Args::default() });
        let mut reader = Reader::default();
        ctx.files = reader.read_inputs(&mut ctx.args);
        ctx.args.directives.default_libs.push("MOLD-READER-TEST".to_owned());
        ctx.args.directives.default_libs.push(a.join(name).to_string_lossy().into_owned());
        ctx.args.directives.excluded_libs.push(b.join(name).to_string_lossy().into_owned());
        assert!(reader.read_defaults(&mut ctx));
        assert_eq!(ctx.files.len(), 2);
        assert_eq!(
            ctx.files[1].input.archive_name(),
            Some(a.join(name).as_os_str().as_encoded_bytes())
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mixed_archive() {
        use crate::coff::{FileHeader, FileRecord, IMAGE_FILE_MACHINE_I386, U16};

        let path = std::env::temp_dir().join(format!("mold-coff-mixed-{}.lib", std::process::id()));
        let header =
            FileHeader { machine: U16::new(IMAGE_FILE_MACHINE_I386), ..Default::default() };
        let mut data = b"!<arch>\n".to_vec();
        data.extend_from_slice(b"note.txt/       0           0     0     0       4         `\n");
        data.extend_from_slice(b"text");
        data.extend_from_slice(b"x86.obj/        0           0     0     0       20        `\n");
        data.extend_from_slice(header.as_bytes());
        std::fs::write(&path, data).unwrap();

        let mut ctx =
            Context::<X86_64>::new(Args { inputs: vec![path.clone()], ..Args::default() });
        ctx.files = Reader::default().read_inputs(&mut ctx.args);
        assert_eq!(ctx.files.len(), 1);
        let member = &ctx.files[0];
        assert_eq!(member.input.name, b"x86.obj");
        assert!(!member.alive);
        assert!(member.check_machine::<X86_64>().is_err());
        assert!(InputFile::parse::<X86_64>(member.input, true).is_err());

        let note = Input { name: b"note.txt", data: b"text", ..member.input };
        assert!(InputFile::parse_headers(note, false, false).unwrap().is_none());
        assert!(InputFile::parse_headers(note, true, false).is_err());
        let standalone = Input { archive: None, ..note };
        assert!(InputFile::parse_headers(standalone, false, false).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
