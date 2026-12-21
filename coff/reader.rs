//! File lookup and staging. An archive member is an independent parse
//! job. Its place on the command line and its position in the archive
//! determine its priority even if the jobs finish out of order.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use hashbrown::HashSet;
use mold_common::fatal;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::coff::{FileType, get_file_type};
use crate::context::Context;
use crate::input_files::{Input, InputFile};

fn library_name(path: &Path) -> PathBuf {
    if path.extension().is_none() { path.with_extension("lib") } else { path.to_owned() }
}

/// /nodefaultlib refers to the requested library name, before a search
/// through /libpath. "foo" and "FOO.lib" are interchangeable, but
/// "a/foo.lib" and "b/foo.lib" are different requests.
fn library_key(path: &Path) -> OsString {
    library_name(path).as_os_str().to_ascii_lowercase()
}

/// link.exe ignores repeated object files. Use the path found by the
/// library search, so e.g. "foo" and "./foo.obj" denote the same input.
/// For /wholearchive, aliases of the same library must also agree on
/// whether to extract its members. Resolve symlinks for these libraries
/// without reopening every object file to canonicalize its path.
fn input_key(path: &Path, ty: FileType) -> Option<PathBuf> {
    let key = match ty {
        FileType::Object | FileType::Bitcode => std::path::absolute(path),
        FileType::Archive | FileType::ThinArchive => path.canonicalize(),
        _ => return None,
    }
    .unwrap_or_else(|_| mold_common::path::clean_path(path));
    #[cfg(windows)]
    let key = PathBuf::from(key.as_os_str().to_ascii_lowercase());
    Some(key)
}

// Try opening the file directly. On the usual successful path this
// saves a separate file system query for every command line argument.
fn try_open(path: &Path) -> Option<Input> {
    match Input::open(path) {
        Ok(input) => Some(input),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || !path.is_file() => None,
        Err(e) => fatal!("cannot open {}: {e}", path.display()),
    }
}

fn find_file(args: &Args, path: &Path) -> Input {
    if let Some(input) = try_open(path) {
        return input;
    }
    for dir in &args.libpaths {
        if let Some(input) = try_open(&dir.join(path)) {
            return input;
        }
    }

    // A Windows SDK mounted on a case-sensitive file system may spell
    // a library name differently from the /defaultlib that names it.
    #[cfg(not(windows))]
    if let Some(name) = path.file_name() {
        for dir in std::iter::once(Path::new(".")).chain(args.libpaths.iter().map(PathBuf::as_path))
        {
            if let Some(parent) = dir.join(path).parent()
                && let Ok(entries) = std::fs::read_dir(parent)
                && let Some(entry) =
                    entries.flatten().find(|e| e.file_name().eq_ignore_ascii_case(name))
                && let Some(input) = try_open(&entry.path())
            {
                return input;
            }
        }
    }
    fatal!("cannot open {}", path.display());
}

pub(crate) fn open(args: &Args, path: &Path, default: bool) -> Input {
    // link.exe assumes .obj for a positional input and .lib for a
    // default library. Keep accepting literal extensionless Unix paths.
    if default {
        return find_file(args, &library_name(path));
    }
    if path.extension().is_some() {
        return find_file(args, path);
    }
    #[cfg(not(windows))]
    if let Some(input) = try_open(path) {
        return input;
    }
    find_file(args, &path.with_extension("obj"))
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
    pub fn read_inputs<E: Target>(&mut self, ctx: &mut Context<E>) {
        let paths = std::mem::take(&mut ctx.args.inputs);
        self.read(ctx, paths, false);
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
        self.read(ctx, paths, true);
        ctx.files.len() != len
    }

    fn read<E: Target>(&mut self, ctx: &mut Context<E>, paths: Vec<PathBuf>, default: bool) {
        if paths.is_empty() {
            return;
        }
        let _t = ctx.timer("read_input_files");
        // Classifying a mapped file can fault in the first page. Do it
        // in the worker that opened the file, along with canonicalizing
        // archive paths. Only duplicate suppression needs input order.
        let opened: Vec<_> = paths
            .par_iter()
            .map(|p| {
                let input = open(&ctx.args, p, default);
                let ty = get_file_type(input.data);
                (input, ty, input_key(input.path(), ty))
            })
            .collect();

        // Each /wholearchive:file also occurs in the list of inputs. Find
        // all such archives before removing duplicates, so an ordinary
        // occurrence earlier on the command line gets the flag as well.
        let mut whole_archives = HashSet::new();
        if !default && !ctx.args.whole_archive_files.is_empty() {
            for (path, (_, _, key)) in paths.iter().zip(&opened) {
                if let Some(key) = key
                    && ctx.args.whole_archive_files.contains(path)
                {
                    whole_archives.insert(key.clone());
                }
            }
        }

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
                ctx.args.whole_archive || key.as_ref().is_some_and(|k| whole_archives.contains(k));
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
                // A member for another tool cannot satisfy a reference.
                // Check every /wholearchive input as usual.
                .filter(move |member| {
                    whole
                        || !matches!(
                            get_file_type(member.data),
                            FileType::Unknown | FileType::Archive | FileType::ThinArchive
                        )
                })
                .map(move |member| (member, whole));
            rayon::iter::Either::Right(members)
        });

        parse_inputs(ctx, jobs);
    }
}

/// Use the same symbol table for ordinary inputs, libraries loaded
/// by directives and the object files returned by the LTO backend.
pub fn parse_inputs<E: Target>(
    ctx: &mut Context<E>,
    jobs: impl ParallelIterator<Item = (Input, bool)>,
) {
    let first = ctx.files.len();
    // Keep temporary names separate from the file metadata that
    // survives registration. Rayon extends both vectors in input order.
    let mut batch = (std::mem::take(&mut ctx.files), Vec::new());
    batch.par_extend(jobs.map(|(input, whole)| {
        InputFile::parse_symbols::<E>(input, whole).unwrap_or_else(|err| fatal!("{input}: {err}"))
    }));
    let (files, names) = batch;
    ctx.files = files;
    let _t = ctx.timer("gather_symbols");
    ctx.symbols.gather(&mut ctx.files, first, names);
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
        let args = Args { libpaths: vec![root.clone()], ..Args::default() };
        let name = Path::new("mold-reader-ext");
        let input = root.join(name);
        let obj = input.with_extension("obj");
        let lib = input.with_extension("lib");
        std::fs::write(&obj, b"object").unwrap();
        std::fs::write(&lib, b"library").unwrap();
        assert_eq!(open(&args, name, false).path(), obj);
        assert_eq!(open(&args, name, true).path(), lib);

        std::fs::write(&input, b"extensionless").unwrap();
        assert_eq!(open(&args, &input, false).path(), if cfg!(windows) { obj } else { input });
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
        reader.read_inputs(&mut ctx);
        assert_eq!(ctx.files.len(), 2);
        assert!(ctx.files[0].alive);
        assert!(!ctx.files[1].alive);

        let mut ctx =
            Context::<X86_64>::new(Args { inputs: vec![b.join(name)], ..Args::default() });
        let mut reader = Reader::default();
        reader.read_inputs(&mut ctx);
        ctx.args.directives.default_libs.push("MOLD-READER-TEST".to_owned());
        ctx.args.directives.default_libs.push(a.join(name).to_string_lossy().into_owned());
        ctx.args.directives.excluded_libs.push(b.join(name).to_string_lossy().into_owned());
        assert!(reader.read_defaults(&mut ctx));
        assert_eq!(ctx.files.len(), 2);
        assert_eq!(ctx.files[1].input.archive, Some(a.join(name).as_os_str().as_encoded_bytes()));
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
        Reader::default().read_inputs(&mut ctx);
        assert_eq!(ctx.files.len(), 1);
        let member = &ctx.files[0];
        assert_eq!(member.input.name, b"x86.obj");
        assert!(!member.alive);
        assert!(member.check_machine::<X86_64>().is_err());
        assert!(InputFile::parse::<X86_64>(member.input, true).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
