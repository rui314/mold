//! The GNU ld command line for MinGW targets, translated into the
//! same Args the link.exe frontend (cmdline.rs) produces. Compiler
//! drivers (GCC via collect2, Clang) invoke the linker with GNU-style
//! options when the target is a MinGW triple, e.g.
//!
//!   ld -m i386pep -Bdynamic -o hello.exe crt2.o crtbegin.o \
//!      -L/usr/lib/gcc/... -L/usr/x86_64-w64-mingw32/lib hello.o \
//!      -lmingw32 -lgcc -lmingwex -lmsvcrt ... crtend.o
//!
//! We support the options those drivers and common build systems
//! pass, plus the PE emulation options of GNU ld. Anything else is
//! an error rather than being silently ignored.
//!
//! Defaults follow GNU ld where they differ from link.exe: section
//! GC and ICF are off unless requested, no import library is written
//! unless --out-implib is given, and the stack reserve is 2 MiB.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mold_common::bytes::split_once;
use mold_common::{fatal, out};

use crate::cmdline::{
    Args, Overrides, expand_response_file, host_path, number, read_def_file, version,
};
use crate::repro;

type Result<T> = std::result::Result<T, String>;

const HELP: &str = "Usage: ld [options] file...

  -o FILE, --output FILE       Write the image to FILE
  -e SYMBOL, --entry SYMBOL    Set the entry point
  -u SYMBOL, --undefined SYMBOL  Start with an undefined reference
  -shared                      Create a DLL
  -m EMULATION                 Set emulation (only i386pep is supported)
  -L DIR, --library-path DIR   Add a library search directory
  -l LIB, --library LIB        Search for library LIB
  --gc-sections                Remove unused sections
  --whole-archive              Include all objects from following archives
  --no-whole-archive           Undo --whole-archive
  -Bstatic                     Search for libraries statically
  -Bdynamic                    Search for libraries dynamically
  --subsystem NAME[:VERSION]   Set the target subsystem and version
  --major-os-version N         Set minimum required OS version
  --major-subsystem-version N  Set minimum required subsystem version
  --major-image-version N      Set the image version
  --image-base ADDRESS         Set the image base address
  --section-alignment SIZE     Set section alignment
  --file-alignment SIZE        Set file alignment
  --stack SIZE[,COMMIT]        Set the initial stack size
  --heap SIZE[,COMMIT]         Set the initial heap size
  --out-implib FILE            Write an import library to FILE
  --output-def FILE            Write a .def file to FILE
  --export-all-symbols         Export all global symbols of a DLL
  --exclude-all-symbols        Undo --export-all-symbols
  --nxcompat / --no-nxcompat   Toggle DEP compatibility
  --dynamicbase / --no-dynamicbase  Toggle ASLR
  --Map FILE                   Write a link map to FILE
  @FILE                        Read options and inputs from FILE";

/// Parse the complete GNU-style command line, including argv[0].
pub fn parse_args(argv: &[OsString]) -> Args {
    parse(&argv[1..]).unwrap_or_else(|e| fatal!("{e}"))
}

fn print_version() {
    out!(
        "mold {} ({})",
        env!("CARGO_PKG_VERSION"),
        mold_common::GIT_HASH.unwrap_or("compatible with GNU ld")
    );
    out!("GNU ld (MinGW) emulation: i386pep");
}

fn show_version() -> ! {
    print_version();
    std::process::exit(0);
}

fn show_help() -> ! {
    out!("{}", crate::cmdline::version_string());
    out!("{HELP}");
    std::process::exit(0);
}

/// A number as GNU ld parses it, with an optional K/M/G suffix.
fn sized(s: &str) -> Result<u64> {
    let (digits, mult) = match s.bytes().last() {
        Some(b'K' | b'k') => (&s[..s.len() - 1], 1024),
        Some(b'M' | b'm') => (&s[..s.len() - 1], 1024 * 1024),
        Some(b'G' | b'g') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n = number(digits).map_err(|e| e)?;
    n.checked_mul(mult).ok_or_else(|| format!("number too large: {s}"))
}

fn sized_pair(s: &str) -> Result<(u64, u64)> {
    let (reserve, commit) = s.split_once(',').unwrap_or((s, "4096"));
    Ok((sized(reserve.trim())?, sized(commit.trim())?))
}

fn sized_alignment(s: &str) -> Result<u32> {
    let n = sized(s)?;
    let n = u32::try_from(n).map_err(|_| format!("number too large: {s}"))?;
    if !n.is_power_of_two() {
        return Err(format!("alignment is not a power of two: {s}"));
    }
    Ok(n)
}

fn small(s: &str) -> Result<u16> {
    u16::try_from(sized(s)?).map_err(|_| format!("number too large: {s}"))
}

/// Long options that take a value in the next argument when not given
/// with '='. Used to recognize single-dash long spellings such as
/// -shared and -gc-sections, which GNU ld also accepts.
fn is_long(name: &[u8]) -> bool {
    matches!(
        name,
        b"output"
            | b"entry"
            | b"undefined"
            | b"library"
            | b"library-path"
            | b"map"
            | b"print-map"
            | b"stack"
            | b"heap"
            | b"image-base"
            | b"section-alignment"
            | b"file-alignment"
            | b"subsystem"
            | b"major-os-version"
            | b"minor-os-version"
            | b"major-subsystem-version"
            | b"minor-subsystem-version"
            | b"major-image-version"
            | b"minor-image-version"
            | b"out-implib"
            | b"output-def"
            | b"exclude-symbols"
            | b"exclude-libs"
            | b"exclude-modules-for-implib"
            | b"shared"
            | b"dll"
            | b"static"
            | b"dynamic"
            | b"Bstatic"
            | b"Bdynamic"
            | b"Bshareable"
            | b"gc-sections"
            | b"no-gc-sections"
            | b"print-gc-sections"
            | b"no-print-gc-sections"
            | b"whole-archive"
            | b"no-whole-archive"
            | b"start-group"
            | b"end-group"
            | b"start-lib"
            | b"end-lib"
            | b"as-needed"
            | b"no-as-needed"
            | b"allow-multiple-definition"
            | b"no-allow-multiple-definition"
            | b"no-undefined"
            | b"allow-shlib-undefined"
            | b"no-allow-shlib-undefined"
            | b"export-all-symbols"
            | b"no-export-all-symbols"
            | b"exclude-all-symbols"
            | b"kill-at"
            | b"no-kill-at"
            | b"add-stdcall-alias"
            | b"enable-stdcall-fixup"
            | b"disable-stdcall-fixup"
            | b"enable-auto-import"
            | b"disable-auto-import"
            | b"enable-runtime-pseudo-reloc"
            | b"disable-runtime-pseudo-reloc"
            | b"no-runtime-pseudo-reloc"
            | b"enable-auto-image-base"
            | b"disable-auto-image-base"
            | b"compat-implib"
            | b"insert-timestamp"
            | b"no-insert-timestamp"
            | b"disable-insert-timestamp"
            | b"high-entropy-va"
            | b"no-high-entropy-va"
            | b"disable-high-entropy-va"
            | b"dynamicbase"
            | b"no-dynamicbase"
            | b"disable-dynamicbase"
            | b"nxcompat"
            | b"no-nxcompat"
            | b"disable-nxcompat"
            | b"forceinteg"
            | b"no-forceinteg"
            | b"disable-forceinteg"
            | b"tsaware"
            | b"no-tsaware"
            | b"disable-tsaware"
            | b"no-isolation"
            | b"disable-no-isolation"
            | b"enable-no-isolation"
            | b"no-seh"
            | b"disable-no-seh"
            | b"no-bind"
            | b"disable-no-bind"
            | b"wdmdriver"
            | b"disable-wdmdriver"
            | b"large-address-aware"
            | b"disable-large-address-aware"
            | b"enable-reloc-section"
            | b"disable-reloc-section"
            | b"enable-long-section-names"
            | b"disable-long-section-names"
            | b"leading-underscore"
            | b"no-leading-underscore"
            | b"support-old-code"
            | b"verbose"
            | b"version"
            | b"help"
            | b"cref"
            | b"no-warnings"
            | b"fatal-warnings"
            | b"no-fatal-warnings"
            | b"strip-all"
            | b"strip-debug"
            | b"discard-all"
            | b"discard-locals"
            | b"discard-none"
            | b"strip-discarded"
            | b"no-strip-discarded"
            | b"no-define-common"
            | b"warn-common"
            | b"no-warn-common"
            | b"check-sections"
            | b"no-check-sections"
            | b"demangle"
            | b"no-demangle"
            | b"relax"
            | b"no-relax"
            | b"stats"
            | b"no-stats"
            | b"pie"
            | b"pic-executable"
            | b"no-pie"
            | b"plugin"
            | b"plugin-opt"
            | b"soname"
            | b"oformat"
            | b"dependency-file"
            | b"base_file"
            | b"build-id"
            | b"push-state"
            | b"pop-state"
            | b"trace"
            | b"trace-symbol"
            | b"require-defined"
            | b"sort-common"
            | b"no-sort-common"
            | b"hash-size"
            | b"spare-dynamic-tags"
            | b"split-by-file"
            | b"split-by-reloc"
            | b"section-ordering-file"
            | b"enable-linker-version"
            | b"disable-linker-version"
            | b"enable-non-contiguous-regions"
            | b"enable-non-contiguous-regions-warnings"
            | b"force-group-allocation"
            | b"accept-unknown-input-arch"
            | b"no-accept-unknown-input-arch"
            | b"no-keep-memory"
            | b"reduce-memory-overheads"
            | b"max-cache-size"
            | b"print-memory-usage"
            | b"orphan-handling"
            | b"embedded-relocs"
            | b"error-handling-script"
            | b"warn-constructors"
            | b"error-execstack"
            | b"no-error-execstack"
            | b"warn-execstack"
            | b"no-warn-execstack"
            | b"warn-execstack-objects"
            | b"error-rwx-segments"
            | b"no-error-rwx-segments"
            | b"warn-rwx-segments"
            | b"no-warn-rwx-segments"
            | b"warn-multiple-gp"
            | b"warn-once"
            | b"warn-section-align"
            | b"noinhibit-exec"
            | b"undefined-version"
            | b"no-undefined-version"
            | b"dll-search-prefix"
            | b"fuse-ld"
            | b"flto"
            | b"flto-partition"
            | b"map-whole-files"
            | b"no-map-whole-files"
            | b"qmagic"
            | b"link-mapless"
            | b"no-link-mapless"
            | b"default-imported-symver"
            | b"warn-duplicate-exports"
            | b"gc-keep-exported"
            | b"no-gc-keep-exported"
    )
}

fn parse(argv: &[OsString]) -> Result<Args> {
    let mut expanded: Vec<OsString> = Vec::with_capacity(argv.len());
    for arg in argv {
        expand_response_file(arg.as_encoded_bytes(), 0, &mut expanded);
    }

    let mut args = Args::new();
    let mut opts = Overrides::default();
    args.mingw = true;
    args.enable_auto_import = true;
    args.enable_runtime_pseudo_reloc = true;
    args.no_implib = true;
    args.stack = (2 * 1024 * 1024, 4096);
    args.os_version = Some((4, 0));
    args.subsystem_version = Some((5, 2));
    opts.gc = Some(false);
    opts.icf = Some(false);
    opts.ts_aware = Some(false);

    let mut whole_archive = false;
    let mut static_mode = false;
    let mut state_stack: Vec<(bool, bool)> = Vec::new();
    let mut defs: Vec<PathBuf> = Vec::new();
    let mut positional = false;
    let mut os_major: Option<u16> = None;
    let mut os_minor: Option<u16> = None;
    let mut subsys_major: Option<u16> = None;
    let mut subsys_minor: Option<u16> = None;
    let mut image_major: Option<u16> = None;
    let mut image_minor: Option<u16> = None;
    let mut version_shown = false;
    let mut i = 0;

    macro_rules! next_value {
        ($inline:expr) => {
            match $inline {
                Some(v) => v,
                None => {
                    let v = expanded
                        .get(i)
                        .ok_or_else(|| "missing argument".to_string())?
                        .to_string_lossy()
                        .into_owned();
                    i += 1;
                    v
                }
            }
        };
    }

    macro_rules! add_input {
        ($path:expr) => {{
            let path: PathBuf = $path;
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("def")) {
                defs.push(path);
            } else {
                if whole_archive {
                    args.whole_archive_files.push(path.clone());
                }
                args.inputs.push(path);
            }
        }};
    }

    macro_rules! add_library {
        ($name:expr) => {{
            let name: &str = $name;
            if let Some(exact) = name.strip_prefix(':') {
                add_input!(PathBuf::from(exact));
            } else if name.contains('/') || name.contains('\\') {
                add_input!(PathBuf::from(name));
            } else {
                let candidates: Vec<String> = if static_mode {
                    vec![
                        format!("lib{name}.a"),
                        format!("lib{name}.dll.a"),
                        format!("{name}.a"),
                        format!("{name}.dll.a"),
                        format!("lib{name}.lib"),
                        format!("{name}.lib"),
                    ]
                } else {
                    vec![
                        format!("lib{name}.dll.a"),
                        format!("lib{name}.a"),
                        format!("{name}.dll.a"),
                        format!("lib{name}.lib"),
                        format!("{name}.lib"),
                        format!("{name}.a"),
                    ]
                };
                let mut found = None;
                'outer: for cand in candidates {
                    for dir in &args.libpaths {
                        let p = dir.join(&cand);
                        if p.is_file() {
                            found = Some(p);
                            break 'outer;
                        }
                    }
                }
                match found {
                    Some(p) => add_input!(p),
                    // Not found through the -L directories seen so far.
                    // The reader searches again at read time.
                    None => add_input!(PathBuf::from(format!("lib{name}.a"))),
                }
            }
        }};
    }

    while i < expanded.len() {
        let arg = expanded[i].clone();
        i += 1;
        let bytes = arg.as_encoded_bytes();

        if positional {
            add_input!(host_path(bytes));
            continue;
        }
        if bytes == b"--" {
            positional = true;
            continue;
        }
        if bytes == b"-(" || bytes == b"--start-group" {
            continue;
        }
        if bytes == b"-)" || bytes == b"--end-group" {
            continue;
        }

        // Long options, with "--name", "--name=value", "-name" or
        // "-name=value" spellings.
        let long: Option<(&[u8], Option<String>)> = if let Some(rest) = bytes.strip_prefix(b"--") {
            Some(match split_once(rest, b'=') {
                Some((name, value)) => (name, Some(String::from_utf8_lossy(value).into_owned())),
                None => (rest, None),
            })
        } else if bytes.first() == Some(&b'-') && bytes.len() > 1 {
            let rest = &bytes[1..];
            let name = rest.split(|&c| c == b'=').next().unwrap();
            if is_long(name) {
                let value = split_once(rest, b'=')
                    .map(|(_, value)| String::from_utf8_lossy(value).into_owned());
                Some((name, value))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((name, inline)) = long {
            let name = String::from_utf8_lossy(name).into_owned();
            match name.as_str() {
                "version" => show_version(),
                "help" => show_help(),
                "verbose" => args.verbose = true,
                "output" => args.output = host_path(next_value!(inline).as_bytes()),
                "entry" => args.directives.entry = Some(next_value!(inline)),
                "undefined" | "require-defined" => {
                    args.directives.includes.push(next_value!(inline))
                }
                "library" => {
                    let v = next_value!(inline);
                    add_library!(&v);
                }
                "library-path" => args.libpaths.push(host_path(next_value!(inline).as_bytes())),
                "map" | "Map" => args.map = Some(host_path(next_value!(inline).as_bytes())),
                "out-implib" => {
                    args.implib = Some(host_path(next_value!(inline).as_bytes()));
                    args.no_implib = false;
                }
                "output-def" => args.output_def = Some(host_path(next_value!(inline).as_bytes())),
                "exclude-symbols" => {
                    for s in next_value!(inline).split(',') {
                        if !s.is_empty() {
                            args.exclude_symbols.push(s.to_owned());
                        }
                    }
                }
                "stack" => args.stack = sized_pair(&next_value!(inline))?,
                "heap" => args.heap = sized_pair(&next_value!(inline))?,
                "image-base" => args.image_base = Some(sized(&next_value!(inline))?),
                "section-alignment" => args.section_align = sized_alignment(&next_value!(inline))?,
                "file-alignment" => args.file_align = sized_alignment(&next_value!(inline))?,
                "subsystem" => {
                    let v = next_value!(inline);
                    let (name, ver) = match v.split_once(':') {
                        Some((n, ver)) => (n, Some(ver)),
                        None => (v.as_str(), None),
                    };
                    let normalized = name.to_ascii_lowercase().replace('-', "_");
                    if let Ok(n) = normalized.parse::<u16>() {
                        args.directives.subsystem = Some(Some(n));
                        if let Some(ver) = ver {
                            args.directives.subsystem_version = Some(version(ver)?);
                        }
                    } else {
                        let value = match ver {
                            Some(ver) => format!("{normalized},{ver}"),
                            None => normalized,
                        };
                        args.directives.parse_subsystem(&value)?;
                    }
                }
                "major-os-version" => os_major = Some(small(&next_value!(inline))?),
                "minor-os-version" => os_minor = Some(small(&next_value!(inline))?),
                "major-subsystem-version" => subsys_major = Some(small(&next_value!(inline))?),
                "minor-subsystem-version" => subsys_minor = Some(small(&next_value!(inline))?),
                "major-image-version" => image_major = Some(small(&next_value!(inline))?),
                "minor-image-version" => image_minor = Some(small(&next_value!(inline))?),
                // Options that only make sense with a linker script or
                // that mold does not implement.
                "defsym"
                | "script"
                | "default-script"
                | "version-script"
                | "dynamic-list"
                | "section-start"
                | "retain-symbols-file" => {
                    return Err(format!("unsupported option --{name}"));
                }
                "shared" | "dll" => args.dll = true,
                "Bshareable" => args.dll = true,
                "Bstatic" | "static" => static_mode = true,
                "Bdynamic" | "dynamic" => static_mode = false,
                "gc-sections" => opts.gc = Some(true),
                "no-gc-sections" => opts.gc = Some(false),
                "whole-archive" => whole_archive = true,
                "no-whole-archive" => whole_archive = false,
                "push-state" => state_stack.push((whole_archive, static_mode)),
                "pop-state" => {
                    if let Some((w, s)) = state_stack.pop() {
                        whole_archive = w;
                        static_mode = s;
                    }
                }
                "export-all-symbols" => args.export_all_symbols = Some(true),
                "no-export-all-symbols" | "exclude-all-symbols" => {
                    args.export_all_symbols = Some(false)
                }
                "enable-auto-import" => args.enable_auto_import = true,
                "disable-auto-import" => args.enable_auto_import = false,
                "enable-runtime-pseudo-reloc" => args.enable_runtime_pseudo_reloc = true,
                "disable-runtime-pseudo-reloc" | "no-runtime-pseudo-reloc" => {
                    args.enable_runtime_pseudo_reloc = false
                }
                "enable-auto-image-base" => {
                    if let Some(v) = inline {
                        args.image_base = Some(sized(&v)?);
                    }
                }
                "insert-timestamp" => {
                    args.timestamp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as u32);
                }
                "no-insert-timestamp" | "disable-insert-timestamp" => args.timestamp = 0,
                "high-entropy-va" => args.high_entropy_va = true,
                "no-high-entropy-va" | "disable-high-entropy-va" => args.high_entropy_va = false,
                "dynamicbase" => opts.dynamic_base = Some(true),
                "no-dynamicbase" | "disable-dynamicbase" => opts.dynamic_base = Some(false),
                "nxcompat" => args.nx_compat = true,
                "no-nxcompat" | "disable-nxcompat" => args.nx_compat = false,
                "forceinteg" => args.integrity_check = true,
                "no-forceinteg" | "disable-forceinteg" => args.integrity_check = false,
                "tsaware" => opts.ts_aware = Some(true),
                "no-tsaware" | "disable-tsaware" => opts.ts_aware = Some(false),
                "no-isolation" | "enable-no-isolation" => args.allow_isolation = false,
                "disable-no-isolation" => args.allow_isolation = true,
                "no-bind" => args.allow_bind = false,
                "disable-no-bind" => args.allow_bind = true,
                "large-address-aware" => args.large_address_aware = true,
                "disable-large-address-aware" => args.large_address_aware = false,
                "enable-reloc-section" => args.fixed = false,
                "disable-reloc-section" => args.fixed = true,
                "no-pie" => opts.dynamic_base = Some(false),
                "fatal-warnings" => opts.fatal_warnings = true,
                "no-fatal-warnings" => opts.fatal_warnings = false,
                "stats" => {
                    args.stats = true;
                    mold_common::perf::Counter::enable();
                }
                "allow-multiple-definition" => {
                    opts.warnings.push("ignoring --allow-multiple-definition".into())
                }
                // Options with a value that this linker ignores.
                "plugin"
                | "plugin-opt"
                | "soname"
                | "oformat"
                | "dependency-file"
                | "base_file"
                | "exclude-libs"
                | "exclude-modules-for-implib"
                | "section-ordering-file"
                | "trace-symbol"
                | "error-handling-script" => {
                    let _ = next_value!(inline);
                }
                // Options with an optional inline-only value.
                "build-id" | "sort-common" | "hash-size" | "spare-dynamic-tags"
                | "split-by-file" | "split-by-reloc" | "orphan-handling" | "dll-search-prefix"
                | "max-cache-size" => {}
                // Boolean options that are accepted and have no effect
                // on a PE image, or options mold already always does
                // (no symbol table, no demangling surprises, etc.).
                "start-group"
                | "end-group"
                | "start-lib"
                | "end-lib"
                | "as-needed"
                | "no-as-needed"
                | "no-allow-multiple-definition"
                | "no-undefined"
                | "allow-shlib-undefined"
                | "no-allow-shlib-undefined"
                | "kill-at"
                | "no-kill-at"
                | "add-stdcall-alias"
                | "enable-stdcall-fixup"
                | "disable-stdcall-fixup"
                | "disable-auto-image-base"
                | "compat-implib"
                | "no-seh"
                | "disable-no-seh"
                | "wdmdriver"
                | "disable-wdmdriver"
                | "enable-long-section-names"
                | "disable-long-section-names"
                | "leading-underscore"
                | "no-leading-underscore"
                | "support-old-code"
                | "print-map"
                | "print-gc-sections"
                | "no-print-gc-sections"
                | "cref"
                | "no-warnings"
                | "strip-all"
                | "strip-debug"
                | "discard-all"
                | "discard-locals"
                | "discard-none"
                | "strip-discarded"
                | "no-strip-discarded"
                | "no-define-common"
                | "warn-common"
                | "no-warn-common"
                | "check-sections"
                | "no-check-sections"
                | "demangle"
                | "no-demangle"
                | "relax"
                | "no-relax"
                | "no-stats"
                | "pie"
                | "pic-executable"
                | "trace"
                | "no-sort-common"
                | "fuse-ld"
                | "flto"
                | "flto-partition"
                | "map-whole-files"
                | "no-map-whole-files"
                | "qmagic"
                | "link-mapless"
                | "no-link-mapless"
                | "undefined-version"
                | "no-undefined-version"
                | "default-imported-symver"
                | "warn-duplicate-exports"
                | "gc-keep-exported"
                | "no-gc-keep-exported"
                | "enable-linker-version"
                | "disable-linker-version"
                | "enable-non-contiguous-regions"
                | "enable-non-contiguous-regions-warnings"
                | "force-group-allocation"
                | "accept-unknown-input-arch"
                | "no-accept-unknown-input-arch"
                | "no-keep-memory"
                | "reduce-memory-overheads"
                | "print-memory-usage"
                | "embedded-relocs"
                | "warn-constructors"
                | "error-execstack"
                | "no-error-execstack"
                | "warn-execstack"
                | "no-warn-execstack"
                | "warn-execstack-objects"
                | "error-rwx-segments"
                | "no-error-rwx-segments"
                | "warn-rwx-segments"
                | "no-warn-rwx-segments"
                | "warn-multiple-gp"
                | "warn-once"
                | "warn-section-align"
                | "noinhibit-exec" => {}
                other => return Err(format!("unsupported option --{other}")),
            }
            continue;
        }

        if bytes.first() == Some(&b'-') && bytes.len() > 1 {
            // Exact multi-letter short spellings first.
            match bytes {
                b"-Bdynamic" | b"-dy" | b"-call_shared" => {
                    static_mode = false;
                    continue;
                }
                b"-Bstatic" | b"-dn" | b"-non_shared" | b"-static" => {
                    static_mode = true;
                    continue;
                }
                b"-Bshareable" | b"-shared" => {
                    args.dll = true;
                    continue;
                }
                b"-Map" => {
                    let v = next_value!(None::<String>);
                    args.map = Some(host_path(v.as_bytes()));
                    continue;
                }
                _ => {}
            }
            if let Some(rest) = bytes.strip_prefix(b"-Map=") {
                args.map = Some(host_path(rest));
                continue;
            }
            if bytes.starts_with(b"-plugin-opt=") || bytes.starts_with(b"-plugin=") {
                continue;
            }
            if bytes == b"-plugin" || bytes == b"-plugin-opt" {
                let _ = next_value!(None::<String>);
                continue;
            }

            let (opt, attached) = (bytes[1], &bytes[2..]);
            let mut value = || -> Result<String> {
                if !attached.is_empty() {
                    // -oFILE, -lfoo, -Ldir, -m<emulation>, ...
                    Ok(String::from_utf8_lossy(attached).into_owned())
                } else {
                    expanded
                        .get(i)
                        .map(|v| {
                            i += 1;
                            v.to_string_lossy().into_owned()
                        })
                        .ok_or_else(|| "missing argument".to_string())
                }
            };
            match opt {
                b'o' => args.output = host_path(value()?.as_bytes()),
                b'l' => {
                    let v = value()?;
                    add_library!(&v);
                }
                b'L' => args.libpaths.push(host_path(value()?.as_bytes())),
                b'm' => {
                    let v = value()?;
                    match v.as_str() {
                        "i386pep" => {}
                        "i386pe" => {
                            return Err("the i386pe (32-bit) emulation is not \
                                 supported; mold's COFF linker is x86-64 only"
                                .into());
                        }
                        other => return Err(format!("unsupported emulation: {other}")),
                    }
                }
                b'e' => args.directives.entry = Some(value()?),
                b'u' => args.directives.includes.push(value()?),
                b'M' if attached.is_empty() => {}
                b'M' => args.map = Some(host_path(attached)),
                // GNU ld's -v/-V print the version and still link;
                // build systems pass -Wl,-v on every link.
                b'v' | b'V' => {
                    print_version();
                    args.verbose = true;
                    version_shown = true;
                }
                b'y' => {
                    let _ = value()?;
                }
                b'z' => {
                    let _ = value()?;
                }
                b'h' | b'f' | b'b' | b'G' | b'O' => {
                    let _ = value()?;
                }
                b's' | b'S' | b'x' | b't' | b'g' | b'd' | b'n' | b'N' => {}
                b'r' | b'i' => {
                    return Err(
                        "relocatable output (-r) is not supported by the COFF linker".into()
                    );
                }
                b'q' => return Err("--emit-relocs (-q) is not supported by the COFF linker".into()),
                b'T' => {
                    return Err(format!(
                        "unsupported option -T{}",
                        String::from_utf8_lossy(attached)
                    ));
                }
                c => return Err(format!("unsupported option -{}", String::from_utf8_lossy(&[c]))),
            }
            continue;
        }

        add_input!(host_path(bytes));
    }

    if os_major.is_some() || os_minor.is_some() {
        args.os_version = Some((os_major.unwrap_or(4), os_minor.unwrap_or(0)));
    }
    if subsys_major.is_some() || subsys_minor.is_some() {
        args.subsystem_version = Some((subsys_major.unwrap_or(5), subsys_minor.unwrap_or(2)));
    }
    if image_major.is_some() || image_minor.is_some() {
        args.version = (image_major.unwrap_or(0), image_minor.unwrap_or(0));
    }

    if version_shown && args.inputs.is_empty() && defs.is_empty() {
        std::process::exit(0);
    }

    let mut defs = defs.into_iter();
    if let Some(def) = defs.next() {
        args.def = Some(def);
    }
    for def in defs {
        read_def_file(&def, &mut args)?;
    }

    repro::init(false, None);
    args.finish(opts)?;
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coff::IMAGE_SUBSYSTEM_WINDOWS_GUI;
    use std::path::Path;

    fn options(argv: &[&str]) -> Result<Args> {
        let argv: Vec<_> = argv.iter().map(OsString::from).collect();
        parse(&argv)
    }

    #[test]
    fn gcc_style_line() {
        let a = options(&[
            "-m",
            "i386pep",
            "-Bdynamic",
            "-o",
            "hello.exe",
            "crt2.o",
            "crtbegin.o",
            "-L/usr/lib/gcc/lib",
            "-L.",
            "hello.o",
            "-lmingw32",
            "-lmsvcrt",
            "crtend.o",
        ])
        .unwrap();
        assert_eq!(a.output, Path::new("hello.exe"));
        assert!(!a.dll && a.mingw);
        assert_eq!(a.libpaths, [Path::new("/usr/lib/gcc/lib"), Path::new(".")]);
        assert_eq!(a.inputs[2], Path::new("hello.o"));
        assert!(!a.gc && !a.icf && a.no_implib);
        assert_eq!(a.stack, (2 * 1024 * 1024, 4096));
        assert_eq!(a.subsystem_version, Some((5, 2)));
        assert_eq!(a.os_version, Some((4, 0)));
    }

    #[test]
    fn attached_forms() {
        let a = options(&["-oout.exe", "-L/lib", "-lfoo", "-l:exact.a", "main.o"]).unwrap();
        assert_eq!(a.output, Path::new("out.exe"));
        assert_eq!(a.libpaths, [Path::new("/lib")]);
        assert!(a.inputs.iter().any(|p| p == Path::new("libfoo.a")));
        assert!(a.inputs.iter().any(|p| p == Path::new("exact.a")));
    }

    #[test]
    fn shared_library_options() {
        let a = options(&[
            "--shared",
            "-o",
            "libfoo.dll",
            "--out-implib",
            "libfoo.dll.a",
            "--output-def",
            "foo.def.out",
            "--subsystem",
            "windows",
            "--gc-sections",
            "--export-all-symbols",
            "--exclude-symbols",
            "hidden,also_hidden",
            "--whole-archive",
            "extra.a",
            "--no-whole-archive",
            "main.o",
        ])
        .unwrap();
        assert!(a.dll && a.gc && a.export_all_symbols == Some(true));
        assert_eq!(a.implib.as_deref(), Some(Path::new("libfoo.dll.a")));
        assert!(!a.no_implib);
        assert_eq!(a.output_def.as_deref(), Some(Path::new("foo.def.out")));
        assert_eq!(a.subsystem, Some(IMAGE_SUBSYSTEM_WINDOWS_GUI));
        assert_eq!(a.exclude_symbols, ["hidden", "also_hidden"]);
        assert_eq!(a.whole_archive_files, [Path::new("extra.a")]);
    }

    #[test]
    fn image_options() {
        let a = options(&[
            "--stack",
            "0x400000,0x8000",
            "--heap",
            "1M",
            "--image-base",
            "0x180000000",
            "--major-subsystem-version",
            "6",
            "--major-os-version",
            "6",
            "--minor-os-version",
            "1",
            "--no-nxcompat",
            "--disable-dynamicbase",
            "-u",
            "needed_symbol",
            "-e",
            "start",
            "main.o",
        ])
        .unwrap();
        assert_eq!(a.stack, (0x400000, 0x8000));
        assert_eq!(a.heap, (1024 * 1024, 4096));
        assert_eq!(a.image_base, Some(0x180000000));
        assert_eq!(a.subsystem_version, Some((6, 2)));
        assert_eq!(a.os_version, Some((6, 1)));
        assert!(!a.nx_compat && !a.dynamic_base);
        assert_eq!(a.directives.includes, ["needed_symbol"]);
        assert_eq!(a.entry.as_deref(), Some("start"));
    }

    #[test]
    fn subsystem_version() {
        let a = options(&["--subsystem", "windows:6.01", "main.o"]).unwrap();
        assert_eq!(a.subsystem, Some(IMAGE_SUBSYSTEM_WINDOWS_GUI));
        assert_eq!(a.subsystem_version, Some((6, 1)));
    }

    #[test]
    fn def_input() {
        let temp = std::env::temp_dir().join(format!("mold-mingw-def-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let def = temp.join("foo.def");
        std::fs::write(&def, "LIBRARY foo\nEXPORTS\n    bar\n").unwrap();
        let a = options(&[def.to_str().unwrap(), "main.o"]).unwrap();
        assert_eq!(a.def.as_deref(), Some(def.as_path()));
        assert_eq!(a.inputs, [Path::new("main.o")]);
        assert_eq!(a.module_name.as_deref(), Some("foo.dll"));
        std::fs::remove_file(&def).unwrap();
        std::fs::remove_dir(temp).unwrap();
    }

    #[test]
    fn verbose_does_not_exit() {
        // -Wl,-v reaches the linker on every CMake link; it must
        // print the version and still link.
        let a = options(&["-v", "-o", "x.exe", "main.o"]).unwrap();
        assert_eq!(a.output, Path::new("x.exe"));
        assert_eq!(a.inputs, [Path::new("main.o")]);
        assert!(a.verbose);
    }

    #[test]
    fn malformed_options() {
        for bad in ["-m i386pe", "--bogus-option", "-r", "--defsym", "--script", "-Zunknown"] {
            let argv: Vec<_> = bad.split(' ').collect();
            let mut full = argv.clone();
            full.push("main.o");
            assert!(options(&full).is_err(), "{bad}");
        }
        assert!(options(&["-m", "i386pe", "main.o"]).is_err());
        assert!(options(&["-o"]).is_err());
    }
}
