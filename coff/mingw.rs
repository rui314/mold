//! MinGW extensions to PE/COFF.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hashbrown::HashMap;
use mold_common::bytes::{display, split_once};
use mold_common::demangle::demangle_cpp;
use mold_common::endian::{read_ul16, read_ul32, write_ul32};
use mold_common::glob::{Glob, GlobBuilder};
use mold_common::linker_script::{has_wildcard, read_version_body, tokenize};
use mold_common::mapped_file::MappedFile;
use mold_common::mem::leak_bytes;
use mold_common::{fatal, out};
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::ChunkId;
use crate::chunks::output_section::name_without_suffix;
use crate::cmdline::{
    Args, BuildId, Export, Manifest, Overrides, alignment, number, sized_number, sizes,
    split_exclusions,
};
use crate::coff::*;
use crate::context::Context;
use crate::input_files::{FileKind, Input, InputFile};
use crate::input_sections::{Comdat, SectionId};
use crate::symbol::{Origin, SymbolId, SymbolTable, c_name};

const HELP: &str = "mold MinGW linker

Usage: ld -m EMULATION [options] file...

Input and output
  -m EMULATION                   Select i386pe, i386pep, arm64pe or aarch64pe
  -o FILE                        Write the image to FILE
  -e SYMBOL                      Set the entry point
  -u SYMBOL                      Require SYMBOL
  -L DIR                         Add a library search directory
  -l NAME                        Search for a library
  --dll-search-prefix STR        Try STRname.dll before libname.dll
  -Bstatic, -Bdynamic            Select static or dynamic libraries
  --whole-archive                Include all members of subsequent archives
  --no-whole-archive             Resume normal archive extraction
  --push-state                   Save the current input file options
  --pop-state                    Restore the saved input file options
  --[no-]gc-sections             Discard unreferenced COMDAT sections
  -plugin FILE                   Use the GCC linker plugin for LTO
  -plugin-opt ARG                Pass ARG to the linker plugin
  -Map FILE                      Write a link map

DLLs and symbols
  --shared, --dll                Create a DLL
  --out-implib FILE              Write an import library
  --output-def FILE              Write the final exports to a .def file
  --export-all-symbols           Export global symbols from input objects
  --exclude-all-symbols          Disable automatic exports
  --exclude-symbols LIST         Omit these symbols from automatic exports
  --exclude-libs LIST            Omit exports from these archives or ALL
  --version-script FILE          Filter automatic DLL exports
  --enable-auto-import           Allow DLL data references without dllimport
  --disable-auto-import          Require dllimport for imported data
  --enable-runtime-pseudo-reloc  Let the CRT fix up DLL data references
  --disable-runtime-pseudo-reloc Reject references needing runtime fixups

PE image
  --subsystem NAME[:V]           Set the subsystem and its version
  --major-subsystem-version N    Set the subsystem major version
  --minor-subsystem-version N    Set the subsystem minor version
  --major-os-version N           Set the minimum OS major version
  --minor-os-version N           Set the minimum OS minor version
  --major-image-version N        Set the image major version
  --minor-image-version N        Set the image minor version
  --[no-]insert-timestamp        Use the current time or zero in the PE header
  --image-base ADDR              Set the preferred load address
  --default-image-base-low       Use default addresses below 4 GB
  --default-image-base-high      Use default addresses above 4 GB
  --file-alignment N             Align sections in the file to N bytes
  --section-alignment N          Align sections in memory to N bytes
  --stack RESERVE[,COMMIT]       Set stack sizes in bytes
  --heap RESERVE[,COMMIT]        Set heap sizes in bytes
  --enable-long-section-names    Keep section names longer than 8 bytes
  --disable-long-section-names   Truncate section names to 8 bytes
  --enable-reloc-section         Emit base relocations
  --disable-reloc-section        Omit base relocations and disable ASLR
  --[disable-]dynamicbase        Enable address space randomization
  --[disable-]high-entropy-va    Enable high-entropy ASLR
  --[disable-]nxcompat           Mark the image as compatible with DEP
  --[disable-]forceinteg         Require code integrity checks
  --[disable-]no-isolation       Disable side-by-side isolation
  --[disable-]no-seh             Declare that the image uses no SEH
  --[disable-]no-bind            Prevent binding the image
  --[disable-]wdmdriver          Mark the image as a WDM driver
  --[disable-]tsaware            Mark the image as Terminal Server aware
  --support-old-code             Accepted for ARM compatibility, ignored

Debug information and diagnostics
  -s, -S, --strip-debug          Omit DWARF debug information
  --pdb=[FILE]                   Write CodeView debug information to a PDB
  --build-id[=STYLE]             Write a CodeView GUID (md5, sha1, uuid, 0xHEX
                                 or none)
  --verbose                      Trace input files
  --[no-]fatal-warnings          Treat warnings as errors
  --help                         Print this message
  --version                      Print the linker version
";

fn find_library(
    dirs: &[PathBuf],
    name: &str,
    static_only: bool,
    dll_prefix: Option<&str>,
) -> Result<PathBuf, String> {
    let names = if let Some(file) = name.strip_prefix(':') {
        vec![file.to_owned()]
    } else {
        let mut names = Vec::new();
        if !static_only {
            names.push(format!("lib{name}.dll.a"));
            names.push(format!("{name}.dll.a"));
        }
        names.extend([format!("lib{name}.a"), format!("{name}.lib"), format!("lib{name}.lib")]);
        if !static_only {
            if let Some(prefix) = dll_prefix {
                names.push(format!("{prefix}{name}.dll"));
            }
            names.extend([format!("lib{name}.dll"), format!("{name}.dll")]);
        }
        names
    };
    for dir in dirs {
        for file in &names {
            let path = dir.join(file);
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    Err(format!("cannot find -l{name}"))
}

fn build_id(style: &str) -> Result<Option<BuildId>, String> {
    match style {
        "none" => Ok(None),
        // As for ELF, hash styles select the size of a content hash.
        // A CodeView GUID always has exactly 16 bytes.
        "md5" | "sha1" => Ok(Some(BuildId::Hash)),
        "uuid" => Ok(Some(BuildId::Guid(uuid::Uuid::new_v4().to_bytes_le()))),
        _ => {
            let digits = style
                .strip_prefix("0x")
                .or_else(|| style.strip_prefix("0X"))
                .filter(|s| {
                    !s.is_empty() && s.len() % 2 == 0 && s.bytes().all(|c| c.is_ascii_hexdigit())
                })
                .ok_or_else(|| format!("invalid build ID: {style}"))?;
            let mut bytes = [0; 16];
            for (dst, pair) in bytes.iter_mut().zip(digits.as_bytes().chunks(2)) {
                *dst = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
            }
            Ok(Some(BuildId::Guid(uuid::Uuid::from_bytes(bytes).to_bytes_le())))
        }
    }
}

pub fn mingw_linker(name: &[u8]) -> Option<u16> {
    match name.strip_suffix(b".mold").unwrap_or(name) {
        b"mingw" | b"x86_64-w64-mingw32-ld" => Some(IMAGE_FILE_MACHINE_AMD64),
        b"i686-w64-mingw32-ld" | b"i386-w64-mingw32-ld" => Some(IMAGE_FILE_MACHINE_I386),
        b"aarch64-w64-mingw32-ld" => Some(IMAGE_FILE_MACHINE_ARM64),
        _ => None,
    }
}

fn machine(emulation: &[u8]) -> Option<u16> {
    match emulation {
        b"i386pe" => Some(IMAGE_FILE_MACHINE_I386),
        b"i386pep" => Some(IMAGE_FILE_MACHINE_AMD64),
        b"arm64pe" | b"aarch64pe" => Some(IMAGE_FILE_MACHINE_ARM64),
        _ => None,
    }
}

pub fn mingw_emulation(argv: &[Cow<'_, OsStr>]) -> Option<u16> {
    argv.windows(2).take_while(|w| &*w[1] != "--").find_map(|w| {
        let s = w[1].as_encoded_bytes();
        machine(if &*w[0] == "-m" { s } else { s.strip_prefix(b"-m")? })
    })
}

/// Parse the expanded MinGW command line, including argv[0].
pub fn parse_args(argv: Vec<Cow<'_, OsStr>>, machine: u16) -> Args {
    parse(&argv[1..], machine).unwrap_or_else(|e| fatal!("{e}"))
}

fn parse(argv: &[Cow<'_, OsStr>], default_machine: u16) -> Result<Args, String> {
    let mut args = Args::new();
    let mut opts = Overrides::default();
    args.machine = default_machine;
    args.mingw = true;
    args.dwarf = true;
    args.auto_import = true;
    args.runtime_pseudo_reloc = true;
    args.output = "a.exe".into();
    args.manifest = Manifest::No;
    args.stack = (2 * 1024 * 1024, 4096);
    opts.gc = Some(false);
    opts.icf = Some(false);
    opts.ts_aware = Some(false);
    let mut dll_prefix = None;
    let mut low_image_base = false;
    let mut os_version = (4, 0);
    let mut subsystem_version = (5, 2);
    let mut whole = false;
    let mut static_only = false;
    let mut states = Vec::new();
    let mut positional = false;

    // Every -L applies to every -l, including those to its left. Keep
    // each library's position and the switches in force at that point.
    let mut inputs = Vec::new();
    let mut iter = argv.iter();
    while let Some(os) = iter.next() {
        let arg = os.to_str().ok_or("invalid UTF-8 in MinGW command line")?;
        if positional || !arg.starts_with('-') {
            if Path::new(arg).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("def")) {
                args.def = Some(arg.into());
            } else {
                inputs.push((arg, None, whole));
            }
            continue;
        }
        let mut next = || {
            iter.next().and_then(|s| s.to_str()).ok_or_else(|| format!("missing argument to {arg}"))
        };
        let (key, value) = arg.split_once('=').map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut take = || value.map_or_else(&mut next, Ok);
        match key {
            "--" => positional = true,
            "--help" => {
                out!("{HELP}");
                std::process::exit(0);
            }
            "--version" | "-v" => {
                out!("mold {} (compatible with GNU linkers)", env!("CARGO_PKG_VERSION"));
                if key != "-v" || argv.len() == 1 {
                    std::process::exit(0);
                }
            }
            "--output" => args.output = take()?.into(),
            "--library-path" => args.libpaths.push(take()?.into()),
            "--dll-search-prefix" => dll_prefix = Some(take()?),
            "--library" => inputs.push((take()?, Some(static_only), whole)),
            "-Bstatic" | "-static" | "--static" => static_only = true,
            "-Bdynamic" | "-dy" => static_only = false,
            "--whole-archive" => whole = true,
            "--no-whole-archive" => whole = false,
            "--push-state" | "-push-state" => states.push((whole, static_only)),
            "--pop-state" | "-pop-state" => {
                (whole, static_only) = states.pop().ok_or("no state pushed before popping")?;
            }
            "--entry" | "-entry" => args.directives.entry = Some(take()?.into()),
            "--undefined" | "-undefined" => args.directives.includes.push(take()?.into()),
            "-shared" | "--shared" | "--dll" => args.dll = true,
            "--export-all-symbols"
            | "-export-all-symbols"
            | "--export-dynamic"
            | "-export-dynamic" => args.export_all = Some(true),
            "--exclude-all-symbols" | "-exclude-all-symbols" => args.export_all = Some(false),
            "--exclude-symbols" | "-exclude-symbols" => {
                args.directives.exclude_symbols.extend(split_exclusions(take()?));
            }
            "--exclude-libs" | "-exclude-libs" => {
                args.exclude_libs.extend(split_exclusions(take()?));
            }
            "--enable-auto-import" | "-enable-auto-import" | "--disable-auto-import" => {
                args.auto_import = key != "--disable-auto-import"
            }
            "--enable-runtime-pseudo-reloc"
            | "-enable-runtime-pseudo-reloc"
            | "--disable-runtime-pseudo-reloc" => {
                args.runtime_pseudo_reloc = key != "--disable-runtime-pseudo-reloc"
            }
            "--major-image-version" => args.version.0 = sized_number(take()?)?,
            "--minor-image-version" => args.version.1 = sized_number(take()?)?,
            "--major-os-version" => os_version.0 = sized_number(take()?)?,
            "--minor-os-version" => os_version.1 = sized_number(take()?)?,
            "--major-subsystem-version" => subsystem_version.0 = sized_number(take()?)?,
            "--minor-subsystem-version" => subsystem_version.1 = sized_number(take()?)?,
            // Accepted for compatibility. We don't rewrite stdcall names.
            "--kill-at"
            | "--add-stdcall-alias"
            | "--enable-stdcall-fixup"
            | "-enable-stdcall-fixup"
            | "--disable-stdcall-fixup" => (),
            "--version-script" => args.version_scripts.push(take()?.into()),
            "--out-implib" | "-out-implib" => args.implib = Some(take()?.into()),
            "--output-def" | "-output-def" => args.output_def = Some(take()?.into()),
            "--build-id" => args.build_id = build_id(value.unwrap_or("sha1"))?,
            "--pdb" => {
                let path = take()?;
                args.debug = true;
                args.pdb = (!path.is_empty()).then(|| path.into());
                args.pdb_alt_path = Some("%_PDB%".into());
            }
            "--subsystem" => {
                let spec = take()?;
                let name = if let Some((name, version)) = spec.split_once([':', ',']) {
                    if let Some((major, minor)) = version.split_once('.') {
                        subsystem_version = (sized_number(major)?, sized_number(minor)?);
                    } else {
                        subsystem_version.0 = sized_number(version)?;
                    }
                    name
                } else {
                    spec
                };
                args.directives.parse_subsystem(name)?;
            }
            "--image-base" => args.image_base = Some(number(take()?)?),
            "--default-image-base-low" | "--default-image-base-high" => {
                low_image_base = key == "--default-image-base-low"
            }
            // GCC passes --enable-auto-image-base for DLLs. With ASLR,
            // Windows already chooses a load address for each DLL.
            "--enable-auto-image-base"
            | "-enable-auto-image-base"
            | "--disable-auto-image-base" => (),
            "--stack" => args.directives.stack = Some(sizes(take()?)?),
            "--heap" => args.heap = sizes(take()?)?,
            "--file-alignment" => args.file_align = alignment(take()?)?,
            "--section-alignment" => args.section_align = alignment(take()?)?,
            "--gc-sections" | "--no-gc-sections" => opts.gc = Some(key == "--gc-sections"),
            // High-entropy ASLR requires dynamic base, which in turn
            // requires relocations. Apply the implications in option order.
            "--enable-reloc-section" | "-enable-reloc-section" => args.fixed = false,
            "--disable-reloc-section" | "--disable-dynamicbase" => {
                if key == "--disable-reloc-section" {
                    args.fixed = true;
                }
                opts.dynamic_base = Some(false);
                args.high_entropy_va = false;
            }
            "--dynamicbase" | "--high-entropy-va" => {
                args.fixed = false;
                opts.dynamic_base = Some(true);
                if key == "--high-entropy-va" {
                    args.high_entropy_va = true;
                }
            }
            "--disable-high-entropy-va" => args.high_entropy_va = false,
            "--nxcompat" | "--disable-nxcompat" => args.nx_compat = key == "--nxcompat",
            "--forceinteg" | "--disable-forceinteg" => args.integrity_check = key == "--forceinteg",
            "--no-isolation" | "--disable-no-isolation" => {
                args.allow_isolation = key != "--no-isolation"
            }
            "--no-bind" | "--disable-no-bind" => args.allow_bind = key != "--no-bind",
            "--no-seh" | "--disable-no-seh" => args.no_seh = key == "--no-seh",
            "--wdmdriver" | "--disable-wdmdriver" => args.wdm_driver = key == "--wdmdriver",
            "--tsaware" | "--disable-tsaware" => opts.ts_aware = Some(key == "--tsaware"),
            "--fatal-warnings" | "--no-fatal-warnings" => {
                opts.fatal_warnings = key == "--fatal-warnings"
            }
            "--insert-timestamp" => {
                args.timestamp =
                    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
                        as u32;
            }
            "--no-insert-timestamp" => args.timestamp = 0,
            "-Map" | "--Map" => args.map = Some(take()?.into()),
            "--verbose" | "-t" | "--trace" => args.verbose = true,
            // ARM interworking has no effect on the supported targets.
            "--support-old-code" => (),
            "-plugin" | "--plugin" => args.plugin = take()?.into(),
            "-plugin-opt" | "--plugin-opt" => args.plugin_opt.push(take()?.as_bytes().to_vec()),
            // The driver supplies complete -L paths.
            "--sysroot" => {
                take()?;
            }
            // Only referenced imports appear in the PE import table.
            "--as-needed" | "--no-as-needed" if value.is_none() => (),
            // As in the ELF linker, ignore this layout hint.
            "--sort-common" if matches!(value, None | Some("ascending" | "descending")) => (),
            // PE import libraries have no undefined references to check,
            // and references within a DLL already bind locally.
            "--allow-shlib-undefined"
            | "--no-allow-shlib-undefined"
            | "-Bsymbolic"
            | "-Bsymbolic-functions" => (),
            "-s" | "--strip-all" | "-S" | "--strip-debug" => args.dwarf = false,
            "--enable-long-section-names"
            | "-enable-long-section-names"
            | "--disable-long-section-names" => {
                args.long_section_names = Some(key != "--disable-long-section-names")
            }
            "-g" | "-O1" | "--start-group" | "-start-group" | "--end-group" | "-end-group"
            | "-(" | "-)" | "--no-undefined" => (),
            // Try long options first, so -entry=foo sets the entry to
            // foo while -efoo takes the rest of the argument verbatim.
            _ => {
                let (opt, rest) = arg.split_at_checked(2).unwrap_or((arg, ""));
                let mut take = || if rest.is_empty() { next() } else { Ok(rest) };
                match opt {
                    "-e" => args.directives.entry = Some(take()?.into()),
                    "-u" => args.directives.includes.push(take()?.into()),
                    "-o" => args.output = take()?.into(),
                    "-L" => args.libpaths.push(take()?.into()),
                    "-l" => inputs.push((take()?, Some(static_only), whole)),
                    "-m" => {
                        let emulation = take()?;
                        args.machine = machine(emulation.as_bytes())
                            .ok_or_else(|| format!("unsupported emulation: {emulation}"))?;
                    }
                    _ => return Err(format!("unsupported MinGW option: {arg}")),
                }
            }
        }
    }
    for (name, library, whole) in inputs {
        let path = match library {
            Some(mode) => find_library(&args.libpaths, name, mode, dll_prefix)?,
            None => PathBuf::from(name),
        };
        if whole {
            args.whole_archive_files.push(path.clone());
        }
        args.inputs.push(path);
    }
    args.os_version = Some(os_version);
    args.directives.subsystem_version = Some(subsystem_version);
    args.no_implib = args.implib.is_none();
    let i386 = args.machine == IMAGE_FILE_MACHINE_I386;
    let image_base = if i386 { "___ImageBase" } else { "__ImageBase" };
    args.directives.alternate_names.push(("__image_base__".into(), image_base.into()));
    args.directives.subsystem.get_or_insert(Some(IMAGE_SUBSYSTEM_WINDOWS_CUI));
    args.directives.entry.get_or_insert_with(|| {
        let gui = args.directives.subsystem == Some(Some(IMAGE_SUBSYSTEM_WINDOWS_GUI));
        match (i386, args.dll, gui) {
            (true, true, _) => "_DllMainCRTStartup@12",
            (false, true, _) => "DllMainCRTStartup",
            (true, _, true) => "_WinMainCRTStartup",
            (false, _, true) => "WinMainCRTStartup",
            (true, _, _) => "_mainCRTStartup",
            (false, _, _) => "mainCRTStartup",
        }
        .into()
    });
    args.finish(opts)?;

    // An explicit base on the command line or in a .def file wins.
    if low_image_base && args.image_base.is_none() {
        args.image_base = Some(if args.dll { 0x10000000 } else { 0x400000 });
    }
    Ok(args)
}

// A DLL on the command line acts like a lazy import library. Its
// named exports supply the same import records as short COFF imports.
pub fn read_dll(input: Input, machine: u16) -> Result<Vec<InputFile>, String> {
    let data = input.data;
    let offset = read_ul32(data.get(60..64).ok_or("truncated DOS header")?) as usize;
    let pe =
        data.get(offset..).and_then(|s| s.strip_prefix(b"PE\0\0")).ok_or("invalid PE signature")?;
    let (file, rest) = header::<FileHeader>(pe).ok_or("truncated PE header")?;
    if file.characteristics.get() & IMAGE_FILE_DLL == 0 || file.machine.get() != machine {
        return Err("expected a DLL for the selected target".into());
    }
    let (optional, sections) = rest
        .split_at_checked(file.optional_header_size.get() as usize)
        .ok_or("truncated PE optional header")?;
    let (count, dirs) = if machine == IMAGE_FILE_MACHINE_I386 {
        let (hdr, _) = header::<OptionalHeader32>(optional).ok_or("truncated PE32 header")?;
        if hdr.magic.get() != 0x10b {
            return Err("expected a PE32 image".into());
        }
        (hdr.num_directories, &hdr.directories)
    } else {
        let (hdr, _) = header::<OptionalHeader64>(optional).ok_or("truncated PE32+ header")?;
        if hdr.magic.get() != 0x20b {
            return Err("expected a PE32+ image".into());
        }
        (hdr.num_directories, &hdr.directories)
    };
    let [rva, size] = dirs[IMAGE_DIRECTORY_ENTRY_EXPORT].map(|v| v.get());
    if count.get() == 0 || rva == 0 {
        return Ok(Vec::new());
    }

    let sections = table::<SectionHeader>(sections, 0, file.num_sections.get().into(), "section")?;
    let section = |addr: u32| {
        sections
            .iter()
            .find(|s| {
                addr.checked_sub(s.virtual_address.get())
                    .is_some_and(|off| off < s.virtual_size.get().max(s.size.get()))
            })
            .ok_or("invalid RVA in DLL export table")
    };
    let at = |addr| {
        let s = section(addr)?;
        let off = (addr - s.virtual_address.get()) as usize;
        data.get(s.data_offset.get() as usize..)
            .and_then(|buf| buf.get(..s.size.get() as usize))
            .and_then(|buf| buf.get(off..))
            .ok_or("truncated DLL export table")
    };
    let string = |addr| {
        split_once(at(addr)?, 0)
            .map(|(s, _)| s)
            .filter(|s| !s.is_empty())
            .ok_or("invalid string in DLL export table")
    };

    let (dir, _) = header::<ExportDirectory>(at(rva)?).ok_or("truncated export directory")?;
    let num_names = dir.num_names.get();
    if num_names == 0 {
        return Ok(Vec::new());
    }
    let dll = string(dir.name.get())?;
    let addresses =
        table::<U32>(at(dir.addresses.get())?, 0, dir.num_addresses.get(), "export address")?;
    let names = table::<U32>(at(dir.names.get())?, 0, num_names, "export name")?;
    let ordinals = table::<U16>(at(dir.ordinals.get())?, 0, num_names, "export ordinal")?;

    let mut imports = Vec::with_capacity(names.len());
    for (i, (name, index)) in names.iter().zip(ordinals).enumerate() {
        let import_name = string(name.get())?;
        let index = index.get() as usize;
        let addr = addresses.get(index).ok_or("invalid export ordinal")?.get();
        // An address inside the export directory is a forwarder string.
        let code = addr.wrapping_sub(rva) < size
            || section(addr)?.characteristics.get() & IMAGE_SCN_MEM_EXECUTE != 0;
        let name = if machine == IMAGE_FILE_MACHINE_I386
            && !crate::i386::is_decorated(import_name, true)
        {
            leak_bytes([b"_", import_name].concat())
        } else {
            import_name
        };
        let imp = ImportObject {
            machine,
            name,
            dll,
            import_name,
            ty: if code { IMPORT_CODE } else { IMPORT_DATA },
            name_type: IMPORT_NAME,
            hint: i as u16,
        };
        imports.push(InputFile::new(input, FileKind::Import(imp), false, &[]));
    }
    Ok(imports)
}

// GNU import libraries contain ordinary COFF objects. Each DLL
// has a head (descriptor), a tail (name and null entries), and one
// member per import. Follow relocations from import to head to tail.
// Member order varies between dlltool and GNU ld, and one archive
// can import from many DLLs.
fn external(obj: CoffObject<'static>, index: usize) -> Option<&'static [u8]> {
    let (_, sym) = obj.symbols.iter().find(|(_, s)| {
        s.section_number() == index as i32 + 1 && s.storage_class() == IMAGE_SYM_CLASS_EXTERNAL
    })?;
    sym.name().ok()
}

fn target(obj: CoffObject<'static>, sec: &SectionHeader, offset: u32) -> Option<&'static [u8]> {
    let rel = obj.relocations(sec).ok()?.iter().find(|r| r.offset.get() == offset)?;
    obj.symbols.get(rel.symbol.get() as usize)?.name().ok()
}

/// Names of external symbols referenced only by ARM64 branch
/// relocations. ARM64 dlltool import stubs have an empty .text for
/// functions as well as for data, so the stub alone cannot tell them
/// apart; the referencing relocations can.
pub fn branch_only_names(files: &[InputFile]) -> hashbrown::HashSet<Vec<u8>> {
    let mut branched: hashbrown::HashSet<Vec<u8>> = hashbrown::HashSet::new();
    let mut addressed: hashbrown::HashSet<Vec<u8>> = hashbrown::HashSet::new();
    for file in files {
        let Some(obj) = file.object() else { continue };
        for sec in obj.sections.iter() {
            if sec.name.starts_with(b".debug") || sec.name.starts_with(b".zdebug") {
                continue;
            }
            let Ok(relocs) = obj.relocations(sec) else { continue };
            for rel in relocs {
                let Some(sym) = obj.symbols.get(rel.symbol.get() as usize) else { continue };
                if sym.storage_class() != IMAGE_SYM_CLASS_EXTERNAL {
                    continue;
                }
                let Ok(name) = sym.name() else { continue };
                if matches!(
                    rel.ty.get(),
                    IMAGE_REL_ARM64_BRANCH26 | IMAGE_REL_ARM64_BRANCH19 | IMAGE_REL_ARM64_BRANCH14
                ) {
                    branched.insert(name.to_vec());
                } else {
                    addressed.insert(name.to_vec());
                }
            }
        }
    }
    branched.difference(&addressed).cloned().collect()
}

pub fn read_imports(files: &mut [InputFile], code_names: &hashbrown::HashSet<Vec<u8>>) {
    const NAME_OFFSET: u32 = std::mem::offset_of!(ImportDescriptor, name) as u32;

    let mut heads = HashMap::new();
    let mut tails = HashMap::new();
    for file in files.iter_mut() {
        let Some(obj) = file.object() else { continue };
        for (index, sec) in obj.sections.iter().enumerate() {
            if &sec.name == b".idata$2"
                && let Some(head) = external(obj, index)
                && let Some(tail) = target(obj, sec, NAME_OFFSET)
            {
                heads.insert(head, tail);
                file.alive = false;
            }
            if &sec.name == b".idata$7"
                && let Some(tail) = external(obj, index)
                && let Ok(data) = obj.section_data(sec)
                && let Some((dll, _)) = split_once(data, 0)
            {
                tails.insert(tail, dll);
                file.alive = false;
            }
        }
    }
    if heads.is_empty() {
        return;
    }

    // Replace each stub by the short import the MSVC linker would
    // read. The existing import writer can then build a single IAT
    // even if the link also includes Microsoft import libraries.
    files.par_iter_mut().for_each(|file| {
        let Some(obj) = file.object() else { return };
        let find = |name| obj.sections.iter().find(|s| &s.name == name);
        let Some(head) = find(b".idata$7").and_then(|s| target(obj, s, 0)) else { return };
        let Some(&dll) = heads.get(head).and_then(|tail| tails.get(tail)) else {
            fatal!("{}: missing import descriptor or DLL name", file.input)
        };
        let Some(index) = obj.sections.iter().position(|s| &s.name == b".idata$5") else {
            return;
        };
        let Some(name) = external(obj, index).and_then(|n| n.strip_prefix(b"__imp_")) else {
            fatal!("{}: missing import pointer", file.input)
        };
        let ty = if find(b".text\0\0\0").is_some_and(|s| s.size.get() != 0)
            || code_names.contains(name)
        {
            IMPORT_CODE
        } else {
            IMPORT_DATA
        };
        let (hint, import_name, name_type) = if let Some((hint, name)) = find(b".idata$6")
            .and_then(|s| obj.section_data(s).ok())
            .and_then(|d| Some((read_ul16(d.get(..2)?), split_once(&d[2..], 0)?.0)))
            && !name.is_empty()
        {
            (hint, name, IMPORT_NAME)
        } else {
            let Ok(data) = obj.section_data(&obj.sections[index]) else {
                fatal!("{}: invalid import slot", file.input)
            };
            let word = if obj.machine == IMAGE_FILE_MACHINE_I386 { 4 } else { 8 };
            if data.len() != word || data[word - 1] != 0x80 {
                fatal!("{}: invalid import by ordinal", file.input);
            }
            (read_ul16(data), &[][..], IMPORT_ORDINAL)
        };
        file.kind = FileKind::Import(ImportObject {
            machine: obj.machine,
            name,
            dll,
            import_name,
            ty,
            name_type,
            hint,
        });
    });
}

// libgcc and libmingw32 contain empty fallback lists. Define these
// symbols before archive extraction so we don't pull those members in.
pub fn define_crt_symbols<E: Target>(symbols: &mut SymbolTable, files: &[InputFile]) {
    for (name, origin) in [
        ("__CTOR_LIST__", Origin::Chunk(ChunkId::Ctors)),
        ("__DTOR_LIST__", Origin::Chunk(ChunkId::Dtors)),
        ("__RUNTIME_PSEUDO_RELOC_LIST__", Origin::Chunk(ChunkId::PseudoRelocs)),
        ("__RUNTIME_PSEUDO_RELOC_LIST_END__", Origin::ChunkEnd(ChunkId::PseudoRelocs)),
    ] {
        let id = symbols.intern_c::<E>(name.as_bytes());
        if symbols[id].owner().is_none_or(|d| !files[d.file.index()].alive) {
            symbols[id].define_synthetic(origin);
        }
    }
}

// PE has no symbol versions. GNU ld uses the global and local patterns
// from version scripts to filter automatic exports only.
struct ExportFilter {
    raw: Glob,
    cpp: Glob,
}

impl ExportFilter {
    fn new(args: &Args) -> Self {
        let mut raw = GlobBuilder::default();
        let mut cpp = GlobBuilder::default();
        // An explicit exclusion beats even an exact global version
        // pattern. --exclude-symbols takes literal names, not globs.
        for name in &args.directives.exclude_symbols {
            raw.add_literal(name.as_bytes(), 6);
        }
        for path in &args.version_scripts {
            let mf = MappedFile::must_open(path);
            let tokens = tokenize(mf);
            let mut tok = tokens.as_slice();
            while let Some(&t) = tok.first() {
                if t != b"{" {
                    tok = &tok[1..]; // Skip the version name.
                }
                tok = read_version_body(mf, tok, |pat, global, is_cpp| {
                    // Exact names beat globs, which beat a bare '*'.
                    // On a tie the global pattern wins.
                    let priority = if pat == b"*" {
                        0
                    } else if has_wildcard(pat) {
                        2
                    } else {
                        4
                    };
                    let builder = if is_cpp { &mut cpp } else { &mut raw };
                    if !builder.add(pat, priority + i64::from(global)) {
                        fatal!("{}: invalid version pattern: {}", path.display(), display(pat));
                    }
                });
            }
        }
        Self { raw: raw.build(), cpp: cpp.build() }
    }

    fn is_local(&self, name: &[u8]) -> bool {
        let mut priority = self.raw.find(name);
        if !self.cpp.is_empty() {
            let demangled = demangle_cpp(name);
            let s = demangled.as_deref().map_or(name, str::as_bytes);
            priority = priority.max(self.cpp.find(s));
        }
        priority >= 0 && priority % 2 == 0
    }
}

fn should_auto_export(args: &Args) -> bool {
    args.export_all.unwrap_or(args.dll && args.directives.exports.is_empty())
}

pub fn prepare_exports<E: Target>(ctx: &mut Context<E>) {
    let filter = ExportFilter::new(&ctx.args);
    if should_auto_export(&ctx.args) {
        auto_export(ctx, &filter);
    }
}

// Export definitions from selected archive members as well as regular
// objects. Omit the startup files and runtime libraries added by GCC.
fn is_excluded_file(input: &Input, libs: &[String]) -> bool {
    let path = input.archive.unwrap_or(input).name;
    let base = path.rsplit(|&c| c == b'/' || c == b'\\').next().unwrap();
    if input.archive.is_some()
        && libs
            .iter()
            .any(|s| s.eq_ignore_ascii_case("ALL") || base.eq_ignore_ascii_case(s.as_bytes()))
    {
        return true;
    }
    matches!(
        base,
        b"crt2.o"
            | b"crt2u.o"
            | b"dllcrt2.o"
            | b"dllcrt2u.o"
            | b"crtbegin.o"
            | b"crtend.o"
            | b"libmingw32.a"
            | b"libmingwex.a"
            | b"libgcc.a"
            | b"libgcc_s.a"
            | b"libgcc_eh.a"
            | b"libstdc++.a"
            | b"libsupc++.a"
            | b"libmsvcrt.a"
            | b"libucrt.a"
            | b"libucrtbase.a"
    )
}

// One LTO output can combine definitions from several archives and
// standalone objects. Check --exclude-libs while we still know which
// input supplied each prevailing definition.
pub fn prepare_lto_exports(
    args: &Args,
    files: &[InputFile],
    symbols: &mut SymbolTable,
    preserve: &mut Vec<&'static [u8]>,
) {
    if !should_auto_export(args) {
        return;
    }
    let candidates: Vec<_> = files
        .par_iter()
        .enumerate()
        .filter(|(_, file)| file.alive && file.is_lto_input())
        .flat_map_iter(|(i, file)| {
            let excluded = is_excluded_file(&file.input, &args.exclude_libs);
            // GCC already keeps potential exports via its plugin resolutions.
            let mut out = vec![];
            if excluded || !file.is_gcc_lto() {
                for (id, _) in file.global_symbols() {
                    if symbols[id].owner().is_some_and(|def| def.file.index() == i) {
                        out.push((id, excluded));
                    }
                }
            }
            out
        })
        .collect();

    for (id, excluded) in candidates {
        let sym = &mut symbols[id];
        sym.lto_export_excluded = excluded;
        // Keep LLVM from internalizing potential exports before
        // auto_export gets to see them.
        if !excluded && !sym.lto_preserved {
            sym.lto_preserved = true;
            preserve.push(sym.name);
        }
    }
}

fn auto_export<E: Target>(ctx: &mut Context<E>, filter: &ExportFilter) {
    let symbols = &ctx.symbols;
    let (exports, roots): (Vec<_>, Vec<_>) = ctx
        .par_objects()
        .filter(|(_, file)| !is_excluded_file(&file.input, &ctx.args.exclude_libs))
        .flat_map_iter(|(file_id, file)| {
            file.global_symbols().filter_map(move |(id, _)| {
                let sym = &symbols[id];
                let Origin::Section(sec, _) = sym.origin else { return None };
                let public = c_name::<E>(sym.name);
                if sec.file != file_id
                    || (file.lto_output && sym.lto_export_excluded)
                    || sym.name.starts_with(b".")
                    || sym.name.starts_with(b"__imp_")
                    || matches!(
                        public,
                        b"DllMain" | b"DllMainCRTStartup" | b"DllMain@12" | b"DllMainCRTStartup@12"
                    )
                {
                    return None;
                }
                // The TLS template does not hold the live value of a variable.
                let section = &file.sections[sec.index as usize];
                if name_without_suffix(section.name) == b".tls" || filter.is_local(public) {
                    return None;
                }
                let target = std::str::from_utf8(sym.name)
                    .unwrap_or_else(|_| fatal!("{}: invalid UTF-8 in export name", file.input));
                let name = std::str::from_utf8(public).unwrap();
                let export = Export {
                    name: name.into(),
                    import_symbol: (name != target).then(|| target.into()),
                    target: target.into(),
                    symbol: Some(id),
                    data: section.flags & IMAGE_SCN_CNT_CODE == 0,
                    ..Default::default()
                };
                Some((export, id))
            })
        })
        .unzip();
    ctx.args.directives.exports.extend(exports);
    ctx.roots.extend(roots);
}

// MinGW permits references to DLL data without dllimport. Link such
// a reference against the IAT slot, then have the CRT adjust it by
// the difference between the address of the slot and its contents.
pub fn auto_import<E: Target>(ctx: &mut Context<E>, imports: &[(SymbolId, Option<SymbolId>)]) {
    for &(iat, _) in imports {
        if let Origin::Import(file, false) = ctx.symbols[iat].origin
            && let FileKind::Import(imp) = ctx.files[file.index()].kind
            && imp.ty == IMPORT_DATA
            && let Some(id) = ctx.symbols.lookup(imp.name)
            && ctx.symbols[id].origin == Origin::Undefined
        {
            ctx.symbols[id].origin = Origin::AutoImport(iat);
        }
    }
}

pub struct PseudoReloc {
    iat: SymbolId,
    section: SectionId,
    offset: u32,
    bits: u32,
}

// The CRT adds the difference between the imported address and the
// IAT slot to an integer. It cannot patch ARM64 instruction fields.
fn pseudo_reloc_bits(machine: u16, ty: u16) -> Option<u32> {
    match (machine, ty) {
        (IMAGE_FILE_MACHINE_AMD64, IMAGE_REL_AMD64_ADDR64)
        | (IMAGE_FILE_MACHINE_ARM64, IMAGE_REL_ARM64_ADDR64) => Some(64),
        (
            IMAGE_FILE_MACHINE_I386,
            IMAGE_REL_I386_DIR32 | IMAGE_REL_I386_DIR32NB | IMAGE_REL_I386_REL32,
        )
        | (IMAGE_FILE_MACHINE_AMD64, IMAGE_REL_AMD64_ADDR32)
        | (IMAGE_FILE_MACHINE_AMD64, IMAGE_REL_AMD64_REL32..=IMAGE_REL_AMD64_REL32_5)
        | (IMAGE_FILE_MACHINE_ARM64, IMAGE_REL_ARM64_ADDR32) => Some(32),
        // An ADRP+ADD pair gets one entry per instruction, with the
        // instruction's immediate width as the size. The CRT rewrites
        // the pair to load the imported address through the IAT slot.
        (IMAGE_FILE_MACHINE_ARM64, IMAGE_REL_ARM64_PAGEBASE_REL21 | IMAGE_REL_ARM64_REL21) => {
            Some(21)
        }
        (
            IMAGE_FILE_MACHINE_ARM64,
            IMAGE_REL_ARM64_PAGEOFFSET_12A | IMAGE_REL_ARM64_PAGEOFFSET_12L,
        ) => Some(12),
        _ => None,
    }
}

pub fn collect_pseudo_relocs<E: Target>(ctx: &Context<E>) -> Vec<PseudoReloc> {
    ctx.par_objects()
        .flat_map_iter(|(file_id, file)| {
            let mut out = vec![];
            for (i, sec) in
                file.sections.iter().enumerate().filter(|(_, s)| s.is_live_code_or_data())
            {
                for rel in sec.relocs(file) {
                    if rel.ty.get() == 0 {
                        continue;
                    }
                    let sym = file.symbols[rel.symbol.get() as usize];
                    if !sym.is_global() {
                        continue;
                    }
                    let Origin::AutoImport(iat) = ctx.symbols[sym].origin else { continue };
                    if !ctx.args.runtime_pseudo_reloc {
                        fatal!(
                            "{}: auto-import of {} requires runtime pseudo-relocations",
                            file.input,
                            ctx.symbols[sym]
                        );
                    }
                    let Some(bits) = pseudo_reloc_bits(E::MACHINE, rel.ty.get()) else {
                        fatal!(
                            "{}: cannot auto-import {} with relocation {:#x}, declare it with __declspec(dllimport)",
                            file.input, ctx.symbols[sym], rel.ty.get()
                        );
                    };
                    out.push(PseudoReloc {
                        iat,
                        section: SectionId::new(file_id, i),
                        offset: rel.offset.get(),
                        bits,
                    });
                }
            }
            out
        })
        .collect()
}

pub fn write_pseudo_relocs<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    // Version 2 starts with two zero words and a version word of 1.
    write_ul32(&mut buf[8..], 1);
    for (r, dst) in ctx.pseudo_relocs.iter().zip(buf[12..].as_chunks_mut::<12>().0) {
        write_ul32(dst, ctx.symbol_addr(r.iat).unwrap().rva);
        write_ul32(&mut dst[4..], r.section.addr(&ctx.files).unwrap().rva + r.offset);
        write_ul32(&mut dst[8..], r.bits);
    }
}

// GAS marks unwind records as COMDATs but gives them no key or
// association. They belong to the function with the same suffix.
pub fn associate_unwind(obj: CoffObject<'_>, groups: &mut [Comdat]) {
    if !groups.iter().any(|g| matches!(g, Comdat::Unkeyed(_))) {
        return;
    }
    let mut functions = HashMap::new();
    for (i, group) in groups.iter().enumerate() {
        if matches!(group, Comdat::Leader(..))
            && let Ok(name) = obj.section_name(&obj.sections[i])
            && let Some(key) = name.strip_prefix(b".text$")
        {
            functions.insert(key, i as u32);
        }
    }
    for (i, group) in groups.iter_mut().enumerate() {
        if matches!(group, Comdat::Unkeyed(_))
            && let Ok(name) = obj.section_name(&obj.sections[i])
            && let Some(key) =
                name.strip_prefix(b".pdata$").or_else(|| name.strip_prefix(b".xdata$"))
            && let Some(&parent) = functions.get(key)
        {
            *group = Comdat::Associative(parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(options: &[&str]) -> Result<Args, String> {
        let argv: Vec<_> = options.iter().map(|s| Cow::Borrowed(OsStr::new(s))).collect();
        parse(&argv, IMAGE_FILE_MACHINE_AMD64)
    }

    fn check_target(triple: &str, emulation: &str, target: u16) {
        let linker = format!("{triple}-w64-mingw32-ld");
        assert_eq!(mingw_linker(linker.as_bytes()), Some(target));
        assert_eq!(mingw_linker(format!("{linker}.mold").as_bytes()), Some(target));
        let joined = format!("-m{emulation}");
        let detect = |opts: &[&str]| {
            let argv: Vec<_> = opts.iter().map(|s| Cow::Borrowed(OsStr::new(s))).collect();
            mingw_emulation(&argv)
        };
        assert_eq!(detect(&["ld", "-m", emulation]), Some(target));
        assert_eq!(detect(&["ld", &joined]), Some(target));
        assert_eq!(detect(&["ld", "--", &joined]), None);
        assert_eq!(args(&[&joined, "a.o"]).unwrap().machine, target);
    }

    #[test]
    fn targets() {
        check_target("i386", "i386pe", IMAGE_FILE_MACHINE_I386);
        check_target("i686", "i386pe", IMAGE_FILE_MACHINE_I386);
        check_target("x86_64", "i386pep", IMAGE_FILE_MACHINE_AMD64);
        check_target("aarch64", "arm64pe", IMAGE_FILE_MACHINE_ARM64);
        check_target("aarch64", "aarch64pe", IMAGE_FILE_MACHINE_ARM64);
    }

    #[test]
    fn i386_entry() {
        for (option, entry) in [
            ("--subsystem=console", "_mainCRTStartup"),
            ("--subsystem=windows", "_WinMainCRTStartup"),
            ("-shared", "_DllMainCRTStartup@12"),
            ("-e_start", "_start"),
        ] {
            let a = args(&["-m", "i386pe", option, "a.o"]).unwrap();
            assert_eq!(a.entry.as_deref(), Some(entry));
        }
    }

    #[test]
    fn i386_pseudo_relocs() {
        let bits = |ty| pseudo_reloc_bits(IMAGE_FILE_MACHINE_I386, ty);
        assert_eq!(bits(IMAGE_REL_I386_DIR32), Some(32));
        assert_eq!(bits(IMAGE_REL_I386_DIR32NB), Some(32));
        assert_eq!(bits(IMAGE_REL_I386_REL32), Some(32));
        assert_eq!(bits(IMAGE_REL_I386_SECTION), None);
    }

    #[test]
    fn arm64_pseudo_relocs() {
        let bits = |ty| pseudo_reloc_bits(IMAGE_FILE_MACHINE_ARM64, ty);
        assert_eq!(bits(IMAGE_REL_ARM64_ADDR64), Some(64));
        assert_eq!(bits(IMAGE_REL_ARM64_ADDR32), Some(32));
        // One entry per instruction of an ADRP+ADD pair, as in BFD.
        assert_eq!(bits(IMAGE_REL_ARM64_PAGEBASE_REL21), Some(21));
        assert_eq!(bits(IMAGE_REL_ARM64_REL21), Some(21));
        assert_eq!(bits(IMAGE_REL_ARM64_PAGEOFFSET_12A), Some(12));
        assert_eq!(bits(IMAGE_REL_ARM64_PAGEOFFSET_12L), Some(12));
        assert_eq!(bits(IMAGE_REL_ARM64_BRANCH26), None);
    }

    #[test]
    fn defaults() {
        let a = args(&["-mi386pep", "a.o"]).unwrap();
        assert_eq!(a.output, Path::new("a.exe"));
        assert_eq!(a.entry.as_deref(), Some("mainCRTStartup"));
        assert_eq!(a.os_version, Some((4, 0)));
        assert_eq!(a.subsystem_version, Some((5, 2)));
        assert!(!a.ts_aware);
        assert!(!a.dll && !a.gc && !a.icf && a.no_implib);
        let a = args(&["--subsystem=windows:6.1", "a.o"]).unwrap();
        assert_eq!(a.entry.as_deref(), Some("WinMainCRTStartup"));
        assert_eq!(a.subsystem_version, Some((6, 1)));
    }

    #[test]
    fn pe_options() {
        let a = args(&[
            "--minor-subsystem-version=3",
            "--subsystem=console:7",
            "--subsystem=windows",
            "--insert-timestamp",
            "a.o",
        ])
        .unwrap();
        assert_eq!(a.subsystem_version, Some((7, 3)));
        assert_ne!(a.timestamp, 0);
        let a = args(&["--insert-timestamp", "--no-insert-timestamp", "a.o"]).unwrap();
        assert_eq!(a.timestamp, 0);
        let a = args(&["--disable-reloc-section", "--enable-reloc-section", "a.o"]).unwrap();
        assert!(!a.fixed && !a.dynamic_base && !a.high_entropy_va);
        let a = args(&["--disable-reloc-section", "--high-entropy-va", "a.o"]).unwrap();
        assert!(!a.fixed && a.dynamic_base && a.high_entropy_va);
    }

    #[test]
    fn dll() {
        let a = args(&[
            "-m",
            "i386pep",
            "-shared",
            "-ofoo.dll",
            "--out-implib=libfoo.dll.a",
            "--whole-archive",
            "foo.a",
            "--no-whole-archive",
            "bar.a",
        ])
        .unwrap();
        assert!(a.dll && !a.no_implib);
        assert_eq!(a.entry.as_deref(), Some("DllMainCRTStartup"));
        assert_eq!(a.implib.as_deref(), Some(Path::new("libfoo.dll.a")));
        assert_eq!(a.inputs, [Path::new("foo.a"), Path::new("bar.a")]);
        assert_eq!(a.whole_archive_files, [Path::new("foo.a")]);
    }

    #[test]
    fn image_base() {
        let a = args(&["--shared", "--enable-auto-image-base", "a.o"]).unwrap();
        assert_eq!(a.image_base, None);
        let a = args(&["--default-image-base-low", "--default-image-base-high", "a.o"]).unwrap();
        assert_eq!(a.image_base, None);
        let a = args(&["--image-base=0x800000", "--default-image-base-low", "a.o"]).unwrap();
        assert_eq!(a.image_base, Some(0x800000));
    }

    #[test]
    fn single_dash_long_options() {
        let a = args(&[
            "-entry=start",
            "-undefined",
            "foo",
            "-out-implib=foo.a",
            "--disable-auto-import",
            "-enable-auto-import",
            "-start-group",
            "a.o",
            "-end-group",
        ])
        .unwrap();
        assert_eq!(a.entry.as_deref(), Some("start"));
        assert_eq!(a.directives.includes, ["foo"]);
        assert!(a.auto_import);
        assert_eq!(a.implib.as_deref(), Some(Path::new("foo.a")));
        assert_eq!(a.inputs, [Path::new("a.o")]);

        let a = args(&["-efoo", "-ubar", "-ofoo=bar", "a.o"]).unwrap();
        assert_eq!(a.entry.as_deref(), Some("foo"));
        assert_eq!(a.directives.includes, ["bar"]);
        assert_eq!(a.output, Path::new("foo=bar"));
        assert_eq!(args(&["-entryfoo", "a.o"]).unwrap().entry.as_deref(), Some("ntryfoo"));
    }

    #[test]
    fn nested_input_state() {
        let a = args(&[
            "--push-state",
            "--whole-archive",
            "a.a",
            "--push-state",
            "--no-whole-archive",
            "b.a",
            "--pop-state",
            "c.a",
            "--pop-state",
            "d.a",
        ])
        .unwrap();
        assert_eq!(a.whole_archive_files, [Path::new("a.a"), Path::new("c.a")]);
        assert!(args(&["--pop-state", "a.o"]).unwrap_err().contains("no state pushed"));
    }

    #[test]
    fn excluded_symbols() {
        let a = args(&[
            "-exclude-symbols=foo,bar",
            "--exclude-symbols",
            "x*:baz",
            "-exclude-libs=ALL",
            "a.o",
        ])
        .unwrap();
        assert_eq!(a.exclude_libs, ["ALL"]);
        assert_eq!(a.entry.as_deref(), Some("mainCRTStartup"));
        let filter = ExportFilter::new(&a);
        for name in ["foo", "bar", "x*", "baz"] {
            assert!(filter.is_local(name.as_bytes()));
        }
        assert!(!filter.is_local(b"xyz"));
    }

    #[test]
    fn diagnostics() {
        assert!(args(&["-m", "unknown", "a.o"]).unwrap_err().contains("unsupported emulation"));
        assert!(args(&["-o"]).unwrap_err().contains("missing argument"));
        assert!(args(&["-lmissing"]).unwrap_err().contains("cannot find -lmissing"));
        assert!(args(&["--unknown"]).unwrap_err().contains("--unknown"));
    }
}
