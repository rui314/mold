//! File lookup and staging. An archive member is an independent parse
//! job. Its place on the command line and its position in the archive
//! determine its priority even if the jobs finish out of order.

use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};

use hashbrown::HashSet;
use mold_common::bytes::display;
use mold_common::fatal;
use mold_common::mem::leak_bytes;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::coff::{FileType, get_file_type};
use crate::context::Context;
use crate::input_files::{FileKind, Input, InputFile};
use crate::lto;
use crate::symbol::{Kind, Origin};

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
    lto_objects: Range<usize>,
    lto_preserve: HashSet<&'static [u8]>,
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
        let _t = ctx.timers.start("read_input_files");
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

        let first = ctx.files.len();
        ctx.files.par_extend(jobs.map(|(input, whole)| {
            InputFile::parse::<E>(input, whole).unwrap_or_else(|err| fatal!("{input}: {err}"))
        }));
        let _t = ctx.timers.start("gather_symbols");
        ctx.symbols.gather(&mut ctx.files, first);
    }

    // Check both input orders before LLVM can internalize a strong
    // definition or choose a prevailing copy. Leave native-only
    // duplicates to the usual check after COMDAT selection.
    fn check_lto_definitions<E: Target>(&mut self, ctx: &Context<E>) -> bool {
        let overrides: Vec<_> = ctx
            .files
            .par_iter()
            .enumerate()
            .filter(|(i, file)| {
                let selected =
                    file.alive || file.replaced && matches!(file.kind, FileKind::Bitcode(_));
                selected && !self.lto_objects.contains(i)
            })
            .flat_map_iter(|(i, file)| {
                let mut overrides = Vec::new();
                for g in &file.globals {
                    if !g.kind.is_definition() {
                        continue;
                    }
                    let sym = &ctx.symbols[g.id];
                    let Some(def) = sym.owner else { continue };
                    let j = def.file.index();
                    if i == j || self.lto_objects.contains(&j) {
                        continue;
                    }
                    // Two COMDATs may coalesce. An ordinary definition
                    // in IR conflicts with either a COMDAT or another
                    // regular definition, even if LLVM could merge them.
                    let other = def.kind(&ctx.files);
                    if let (Kind::Bitcode, k) | (k, Kind::Bitcode) = (g.kind, other)
                        && matches!(
                            k,
                            Kind::Bitcode
                                | Kind::ComdatBitcode
                                | Kind::Defined(..)
                                | Kind::Absolute(_)
                        )
                    {
                        sym.report_duplicate(&ctx.files[j], file);
                    } else if g.kind.is_coalescible_bitcode() && !other.is_coalescible_bitcode() {
                        // Otherwise LLVM could internalize a definition
                        // that a native object overrides.
                        overrides.push(g.name);
                    }
                }
                overrides
            })
            .collect();
        mold_common::error::checkpoint();
        let count = self.lto_preserve.len();
        self.lto_preserve.extend(overrides);
        self.lto_preserve.len() != count
    }

    // Collect definitions LLVM must leave visible outside the bitcode.
    // This set grows as code generation exposes more archive dependencies.
    // Return true if we have new inputs or a missing definition to restore.
    fn update_lto_roots<E: Target>(&mut self, ctx: &Context<E>, inputs: &[&InputFile]) -> bool {
        let mut changed = self.check_lto_definitions(ctx);
        changed |= inputs.iter().any(|f| f.alive);

        let mut keep = |id, generated: bool| {
            let id = match ctx.symbols[id].origin {
                Origin::LocalImport(target) => ctx.canonical(target),
                _ => id,
            };
            let sym = &ctx.symbols[id];
            let Some(def) = sym.owner else { return };
            let i = def.file.index();
            if ctx.files[i].replaced {
                // LLVM omitted the definition in the last batch. Retry
                // only once for each new name required from that batch.
                changed |= self.lto_preserve.insert(sym.name);
            } else if matches!(sym.origin, Origin::Bitcode | Origin::Common(_))
                || !generated && self.lto_objects.contains(&i)
            {
                // Keep references from a native file to LTO output.
                // References within the output itself are LLVM's job.
                self.lto_preserve.insert(sym.name);
            }
        };
        for id in ctx.resolution_roots() {
            keep(ctx.canonical(id), false);
        }
        for (i, file) in ctx.files.iter().enumerate() {
            if !file.alive {
                continue;
            }
            let generated = self.lto_objects.contains(&i);
            for g in &file.globals {
                if g.kind.is_definition() && !matches!(g.kind, Kind::Common(_)) {
                    continue;
                }
                // LLVM sees the original reference, but neither the
                // /alternatename fallback nor the pointer used by a
                // dllimport declaration is explicit in the IR.
                let id = ctx.canonical(g.id);
                if !matches!(file.kind, FileKind::Bitcode(_))
                    || id != g.id
                    || g.name.starts_with(b"__imp_")
                {
                    keep(id, generated);
                }
            }
        }

        changed
    }

    /// Code generation can introduce a call to a runtime function (e.g.
    /// memset), selecting another library member. If that member needs a
    /// definition LLVM internalized, recompile with the extra reference.
    /// This keeps references from unused archive members out of the normal
    /// link. Each retry adds either a new input or a new preserved symbol.
    pub fn compile_bitcode<E: Target>(&mut self, ctx: &mut Context<E>) -> bool {
        let inputs: Vec<_> = ctx
            .files
            .iter()
            .filter(|file| {
                (file.alive || file.replaced) && matches!(file.kind, FileKind::Bitcode(_))
            })
            .collect();
        if inputs.is_empty() || !self.update_lto_roots(ctx, &inputs) {
            return false;
        }

        let _t = ctx.timers.start("lto");
        let mut preserve: Vec<_> = self.lto_preserve.iter().copied().collect();
        preserve.sort_unstable();
        let objs = lto::compile(&inputs, &preserve, &ctx.args).unwrap_or_else(|e| fatal!("{e}"));

        // Retire the entire previous batch together. File and symbol
        // indices already used in the link must remain stable.
        for (i, file) in ctx.files.iter_mut().enumerate() {
            if file.alive
                && (matches!(file.kind, FileKind::Bitcode(_)) || self.lto_objects.contains(&i))
            {
                file.alive = false;
                file.replaced = true;
            }
        }
        let first = ctx.files.len();
        self.lto_objects = first..first + objs.len();
        for (i, obj) in objs.into_iter().enumerate() {
            let name = leak_bytes(format!("lto.{i}.obj").into_bytes());
            let input = Input { name, archive: None, data: leak_bytes(obj) };
            if !matches!(get_file_type(input.data), FileType::Object) {
                fatal!("{}: LTO did not produce a COFF object", display(name));
            }
            let file =
                InputFile::parse::<E>(input, true).unwrap_or_else(|err| fatal!("{input}: {err}"));
            ctx.files.push(file);
        }
        ctx.symbols.gather(&mut ctx.files, first);
        true
    }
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
