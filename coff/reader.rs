//! File lookup and staging. An archive member is an independent parse
//! job. Its place on the command line and its position in the archive
//! determine its priority even if the jobs finish out of order.

use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};

use hashbrown::HashSet;
use mold_common::archive_file;
use mold_common::bytes::display;
use mold_common::fatal;
use mold_common::mapped_file::MappedFile;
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

/// /wholearchive, on the other hand, applies to a particular input file.
/// Use its resolved path even if it first appeared under another spelling.
fn archive_key(path: &Path) -> PathBuf {
    let key = path.canonicalize().unwrap_or_else(|_| mold_common::path::clean_path(path));
    #[cfg(windows)]
    let key = PathBuf::from(key.as_os_str().to_ascii_lowercase());
    key
}

fn find_file(args: &Args, path: &Path) -> PathBuf {
    if path.is_file() {
        return path.to_owned();
    }
    for dir in &args.libpaths {
        let candidate = dir.join(path);
        if candidate.is_file() {
            return candidate;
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
            {
                return entry.path();
            }
        }
    }
    fatal!("cannot open {}", path.display());
}

pub(crate) fn open(args: &Args, path: &Path, default: bool) -> &'static MappedFile {
    // link.exe assumes .obj for a positional input and .lib for a
    // default library. Keep accepting literal extensionless Unix paths.
    let file = if default {
        find_file(args, &library_name(path))
    } else if path.extension().is_none() && (cfg!(windows) || !path.is_file()) {
        find_file(args, &path.with_extension("obj"))
    } else {
        find_file(args, path)
    };
    MappedFile::must_open(file)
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
        let opened: Vec<_> = paths.par_iter().map(|p| open(&ctx.args, p, default)).collect();

        // Each /wholearchive:file also occurs in the list of inputs. Find
        // all such archives before removing duplicates, so an ordinary
        // occurrence earlier on the command line gets the flag as well.
        let mut whole_archives = HashSet::new();
        if !default {
            for (path, mf) in paths.iter().zip(&opened) {
                if ctx.args.whole_archive_files.contains(path) {
                    whole_archives.insert(archive_key(&mf.name));
                }
            }
        }

        let mut inputs = vec![];
        for mf in opened {
            if !matches!(get_file_type(mf.data()), FileType::Archive | FileType::ThinArchive) {
                inputs.push((mf, true));
                continue;
            }
            // An explicit path such as "sdk/foo.lib" satisfies a later
            // /defaultlib:foo even if sdk isn't on the library search path.
            if !default && mf.name.extension().is_some_and(|s| s.eq_ignore_ascii_case("lib")) {
                self.requested.insert(mf.name.file_name().unwrap().to_ascii_lowercase());
            }
            let key = archive_key(&mf.name);
            let whole = ctx.args.whole_archive || whole_archives.contains(&key);
            if self.seen.insert(key) {
                inputs.push((mf, whole));
            }
        }

        let batches: Vec<_> = inputs
            .par_iter()
            .map(|&(mf, whole)| {
                let name = mf.name.as_os_str().as_encoded_bytes();
                let data = mf.data();
                match get_file_type(data) {
                    FileType::Archive => archive_file::members(&mf.name, data)
                        .filter(|member| {
                            !matches!(
                                member.name,
                                b"lib.rmeta" | b"lib.rmeta-link" | b"/<ECSYMBOLS>/"
                            )
                        })
                        .map(|member| {
                            (
                                Input { name: member.name, archive: Some(name), data: member.data },
                                whole,
                            )
                        })
                        .collect::<Vec<_>>(),
                    FileType::ThinArchive => archive_file::read_archive_members(Path::new(""), mf)
                        .map(|child| {
                            (
                                Input {
                                    name: child.name.as_os_str().as_encoded_bytes(),
                                    archive: Some(name),
                                    data: child.data(),
                                },
                                whole,
                            )
                        })
                        .collect(),
                    _ => vec![(Input { name, archive: None, data }, true)],
                }
            })
            .collect();

        let first = ctx.files.len();
        // Parse members independently, preserving archive order even
        // when workers finish out of order.
        let jobs: Vec<_> = batches.into_iter().flatten().collect();
        let batch: Vec<_> = jobs
            .into_par_iter()
            .filter_map(|(input, whole)| {
                // Archives can contain arbitrary payloads, e.g. metadata
                // for another tool. A member without a symbol table
                // cannot be extracted by a reference. Standalone inputs
                // and /wholearchive members still have to be valid.
                if !whole
                    && matches!(
                        get_file_type(input.data),
                        FileType::Unknown | FileType::Archive | FileType::ThinArchive
                    )
                {
                    return None;
                }
                Some(
                    InputFile::parse::<E>(input, whole)
                        .unwrap_or_else(|err| fatal!("{input}: {err}")),
                )
            })
            .collect();
        ctx.files.extend(batch);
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
                    if !matches!(
                        g.kind,
                        Kind::Bitcode | Kind::WeakBitcode | Kind::Defined(..) | Kind::Absolute(_)
                    ) {
                        continue;
                    }
                    let sym = &ctx.symbols[g.id];
                    let Some(def) = sym.owner else { continue };
                    let j = def.file.index();
                    if i == j || self.lto_objects.contains(&j) {
                        continue;
                    }
                    match (g.kind, def.kind(&ctx.files)) {
                        (Kind::Bitcode, Kind::Bitcode | Kind::Defined(..) | Kind::Absolute(_))
                        | (Kind::Defined(..) | Kind::Absolute(_), Kind::Bitcode) => {
                            sym.report_duplicate(&ctx.files[j], file);
                        }
                        // Preserve an overridden weak definition so LLVM cannot
                        // internalize it and inline the wrong implementation.
                        (Kind::WeakBitcode, kind) if kind != Kind::WeakBitcode => {
                            overrides.push(g.name);
                        }
                        _ => (),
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
        assert_eq!(open(&args, name, false).name, obj);
        assert_eq!(open(&args, name, true).name, lib);

        std::fs::write(&input, b"extensionless").unwrap();
        assert_eq!(open(&args, &input, false).name, if cfg!(windows) { obj } else { input });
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
