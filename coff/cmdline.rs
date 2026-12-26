//! The link.exe command line and the linker options embedded in COFF
//! objects. We use the Windows command line syntax even on a Unix host.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use hashbrown::{HashMap, HashSet};
use mold_common::bytes::{display, is_space, os_str, split_once};
use mold_common::perf::Counter;
use mold_common::{error, fatal, out, warn};

use crate::coff::*;
use crate::input_files::must_read;
use crate::repro;
use crate::symbol::SymbolId;

const HELP: &str = "Usage: mold-link [options] file...

  /?                           Show this help
  --version                    Show version information
  @FILE                        Read options and inputs from FILE
  /repro                       Save the link inputs in <output>.repro.tar
  /machine:x64                 Target x86-64 Windows
  /out:FILE                    Write the image to FILE
  /lib                         Create a static library from object files
  /llvmlibthin                 Store paths to the objects in a thin archive
  /entry:SYMBOL                Set the entry point
  /subsystem:NAME[,VERSION]    Set the target subsystem and version
  /dll                         Create a DLL
  /noentry                     Create a DLL without an entry point
  /export:NAME[=SYMBOL]        Export a symbol
  /def:FILE                    Read a module-definition file (use /lib to
                               write only an import library)
  /implib:FILE                 Write the import library to FILE
  /noimplib                    Suppress import library generation
  /delayload:DLL               Resolve imports from DLL on first use
  /libpath:DIR                 Add a library search directory
  /defaultlib:LIB              Add a default library
  /nodefaultlib[:LIB]          Suppress one or all default libraries
  /wholearchive[:LIB]          Include all members of one or all archives
  /include:SYMBOL              Retain SYMBOL
  /alternatename:FROM=TO       Use TO if FROM is undefined
  /merge:FROM=TO               Merge one output section into another
  /section:NAME,FLAGS          Set output section attributes
  /base:ADDRESS                Set the image base address
  /stack:RESERVE[,COMMIT]      Set the stack size
  /heap:RESERVE[,COMMIT]       Set the heap size
  /align:N                     Set section alignment
  /filealign:N                 Set file alignment
  /fixed[:no]                  Omit base relocations
  /dynamicbase[:no]            Enable address space layout randomization
  /nxcompat[:no]               Mark the image as compatible with DEP
  /guard:cf[,ehcont]           Build Control Flow Guard tables
  /debug[:full|none]           Generate debug information
  /pdb:FILE                    Set the PDB filename
  /pdbaltpath:PATH             Set the PDB path recorded in the image
  /pdbpagesize:N               Set PDB page size in bytes
  /natvis:FILE                 Embed visualizers in the PDB
  /map[:FILE]                  Write a link map
  /manifest[:embed|no]         Write, embed or suppress a manifest
  /opt:[no]ref                 Remove unreferenced sections
  /opt:[no]icf                 Fold identical COMDATs
  /opt:lldlto=N                Set LLVM optimization level (0-3)
  /opt:lldltojobs=N            Set the number of LLVM jobs
  /mllvm:OPTION                Forward an option to LLVM
  /threads:N                   Use N worker threads
  /verbose                     Print additional messages
  /stats                       Print input and output statistics
  /time                        Print the time spent in each pass";

/// One export from a /export option or the EXPORTS list of a .def file.
/// For a forwarder, forward_to holds the complete DLL.symbol or DLL.#ordinal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Export {
    pub name: String,
    pub target: String,
    /// Filled during symbol resolution. Forwarders and standalone
    /// import libraries have no target in the current image.
    pub symbol: Option<SymbolId>,
    /// The symbol used by clients of an EXPORTAS or C++ export.
    pub import_symbol: Option<String>,
    pub undecorate: bool,
    pub ordinal: Option<u16>,
    pub noname: bool,
    pub data: bool,
    pub private: bool,
    pub constant: bool,
    pub forward_to: Option<String>,
}

/// Options that can be supplied in an object's .drectve section. Parsing an
/// archive member must not change global state until the member is live.
#[derive(Clone, Debug, Default)]
pub struct Directives {
    pub default_libs: Vec<String>,
    pub no_default_libs: bool,
    pub excluded_libs: Vec<String>,
    pub includes: Vec<String>,
    pub alternate_names: Vec<(String, String)>,
    pub fail_if_mismatch: Vec<(String, String)>,
    pub exports: Vec<Export>,
    pub exclude_symbols: Vec<String>,
    pub merges: HashMap<Vec<u8>, Vec<u8>>,
    pub common_alignments: Vec<(String, u32)>,
    pub section_flags: HashMap<Vec<u8>, u32>,
    pub entry: Option<String>,
    /// Some(None) is an explicit /subsystem:default. It can cancel
    /// a subsystem specified by the command line or an earlier object.
    pub subsystem: Option<Option<u16>>,
    pub subsystem_version: Option<(u16, u16)>,
    pub stack: Option<(u64, u64)>,
    pub checksum: bool,
    pub manifest_dependencies: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Manifest {
    #[default]
    Default,
    No,
    SideBySide,
    Embed(u16),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    #[default]
    Image,
    ImportLibrary,
    Archive {
        thin: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum BuildId {
    Hash,
    Guid([u8; 16]),
}

#[derive(Debug, Default)]
pub struct Args {
    pub mingw: bool,
    pub dwarf: bool,
    pub long_section_names: Option<bool>,
    pub auto_import: bool,
    pub runtime_pseudo_reloc: bool,
    pub export_all: Option<bool>,
    pub exclude_symbols: Vec<String>,
    pub exclude_libs: Vec<String>,
    pub version_scripts: Vec<PathBuf>,
    pub plugin: PathBuf,
    pub plugin_opt: Vec<Vec<u8>>,
    pub inputs: Vec<PathBuf>,
    pub repro: Option<Vec<OsString>>,
    pub output: PathBuf,
    pub output_kind: OutputKind,
    pub libpaths: Vec<PathBuf>,
    pub directives: Directives,
    pub whole_archive: bool,
    pub whole_archive_files: Vec<PathBuf>,
    pub delay_loads: Vec<String>,
    pub delay_unload: bool,

    pub entry: Option<String>,
    pub subsystem: Option<u16>,
    pub subsystem_version: Option<(u16, u16)>,
    pub os_version: Option<(u16, u16)>,
    pub version: (u16, u16),
    pub dll: bool,
    pub no_entry: bool,
    pub image_base: Option<u64>,
    pub stack: (u64, u64),
    pub heap: (u64, u64),
    pub section_align: u32,
    pub file_align: u32,
    pub dynamic_base: bool,
    pub nx_compat: bool,
    pub high_entropy_va: bool,
    pub large_address_aware: bool,
    pub ts_aware: bool,
    pub allow_bind: bool,
    pub allow_isolation: bool,
    pub app_container: bool,
    pub integrity_check: bool,
    pub no_seh: bool,
    pub wdm_driver: bool,
    pub cet_compat: bool,
    pub guard_cf: bool,
    pub guard_longjmp: bool,
    pub guard_ehcont: bool,
    pub fixed: bool,
    pub timestamp: u32,
    pub checksum: bool,

    pub debug: bool,
    pub build_id: Option<BuildId>,
    pub pdb: Option<PathBuf>,
    pub pdb_alt_path: Option<String>,
    pub pdb_page_size: Option<u32>,
    pub pdb_source_path: Option<PathBuf>,
    pub natvis: Vec<PathBuf>,
    pub map: Option<PathBuf>,
    pub implib: Option<PathBuf>,
    pub no_implib: bool,
    pub def: Option<PathBuf>,
    pub output_def: Option<PathBuf>,
    pub module_name: Option<String>,
    pub manifest: Manifest,
    pub manifest_file: Option<PathBuf>,
    pub manifest_inputs: Vec<PathBuf>,
    pub manifest_uac: Option<(String, String)>,

    pub gc: bool,
    pub icf: bool,
    pub lto_opt_level: u8,
    pub lto_jobs: usize,
    pub mllvm: Vec<String>,
    pub thin_lto_cache: Option<PathBuf>,
    pub thread_count: Option<usize>,
    pub verbose: bool,
    pub stats: bool,
    pub perf: bool,
}

type Result<T, E = String> = std::result::Result<T, E>;

/// A /LINKREPRO response file uses relative Windows paths such as
/// ".\one.obj". Make such files usable on a Unix host, too.
pub(crate) fn host_path(s: &[u8]) -> PathBuf {
    if cfg!(not(windows))
        && s.contains(&b'\\')
        && !s.starts_with(b"/")
        && !s.starts_with(b"\\")
        && s.get(1) != Some(&b':')
    {
        let mut path = s.to_vec();
        for c in &mut path {
            if *c == b'\\' {
                *c = b'/';
            }
        }
        return PathBuf::from(os_str(&path));
    }
    PathBuf::from(os_str(s))
}

fn separator(c: u8) -> bool {
    is_space(c) || c == 0
}

/// Response files, LINK, _LINK_ and .drectve all use Windows quoting
/// rules. Unquoted arguments can borrow the input even when they contain
/// backslashes, so most filenames and directives need no copying.
fn split_args(mut data: &[u8]) -> impl Iterator<Item = Cow<'_, [u8]>> {
    std::iter::from_fn(move || {
        let start = data.iter().position(|&c| !separator(c))?;
        data = &data[start..];
        let mut quoted = false;
        let mut buf = Vec::new();
        let mut begin = 0;
        let mut i = 0;
        while i < data.len() {
            let c = data[i];
            if c == b'"' {
                // 2n backslashes followed by a quote represent n backslashes
                // and a delimiter. The (2n+1)th escapes the quote instead.
                let mut j = i;
                while j > begin && data[j - 1] == b'\\' {
                    j -= 1;
                }
                let n = i - j;
                buf.extend_from_slice(&data[begin..j + n / 2]);
                if n % 2 != 0 {
                    buf.push(b'"');
                } else if quoted && data.get(i + 1) == Some(&b'"') {
                    buf.push(b'"');
                    i += 1;
                } else {
                    quoted = !quoted;
                }
                begin = i + 1;
            } else if !quoted && separator(c) {
                break;
            }
            i += 1;
        }
        let (token, rest) = data.split_at(i);
        data = rest;
        if begin == 0 {
            Some(Cow::Borrowed(token))
        } else {
            buf.extend_from_slice(&token[begin..]);
            Some(Cow::Owned(buf))
        }
    })
}

// In a Windows response file a run of backslashes is literal except
// before a quote. This includes the closing quote of the argument.
pub(crate) fn append_argument(out: &mut Vec<u8>, arg: &[u8]) {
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

/// MSVC tools can write UTF-16 text files. rustc uses UTF-16LE with
/// a byte order mark when an MSVC command line no longer fits.
fn decode_text(data: &[u8]) -> Result<Cow<'_, [u8]>, &'static str> {
    let little = data.starts_with(&[0xff, 0xfe]);
    if !little && !data.starts_with(&[0xfe, 0xff]) {
        return Ok(Cow::Borrowed(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)));
    }
    let (words, tail) = data[2..].as_chunks::<2>();
    if !tail.is_empty() {
        return Err("odd number of bytes in UTF-16 input");
    }
    let units = words
        .iter()
        .map(|&bytes| if little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) });
    let text = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| "invalid UTF-16 input")?;
    Ok(Cow::Owned(text.into_bytes()))
}

fn expand_response_file(arg: &[u8], depth: usize, out: &mut Vec<OsString>) {
    let Some(path) = arg.strip_prefix(b"@") else {
        out.push(os_str(arg).to_owned());
        return;
    };
    let path = host_path(path);
    if depth >= 10 {
        fatal!("{}: response file nesting too deep", path.display());
    }
    let buf =
        decode_text(must_read(&path)).unwrap_or_else(|err| fatal!("{}: {err}", path.display()));
    let data = buf.strip_suffix(&[0]).unwrap_or(&buf);
    if data.contains(&0) {
        fatal!("{}: response file contains a NUL byte", path.display());
    }
    for token in split_args(data) {
        expand_response_file(&token, depth + 1, out);
    }
}

/// Expand command-line arguments in order. Do not open @files in directives.
fn expand_args(argv: &[OsString], use_env: bool) -> (Vec<OsString>, bool) {
    let mut args = Vec::with_capacity(argv.len());
    for arg in argv {
        expand_response_file(arg.as_encoded_bytes(), 0, &mut args);
    }
    // Both /lib and /lldignoreenv may come from a response file.
    // The librarian still searches LIB but does not inherit linker
    // options such as /out from LINK or _LINK_.
    let mut librarian = false;
    for arg in args.iter().take_while(|s| *s != "--") {
        if let Some((name, None)) = option(arg) {
            if name.eq_ignore_ascii_case(b"lldignoreenv") {
                return (args, false);
            }
            librarian |= name.eq_ignore_ascii_case(b"lib");
        }
    }
    if !use_env || librarian {
        return (args, use_env);
    }
    if let Some(value) = std::env::var_os("LINK") {
        let mut before = Vec::new();
        for token in split_args(value.as_encoded_bytes()) {
            expand_response_file(&token, 0, &mut before);
        }
        args.splice(..0, before);
    }
    if let Some(value) = std::env::var_os("_LINK_") {
        for token in split_args(value.as_encoded_bytes()) {
            expand_response_file(&token, 0, &mut args);
        }
    }
    (args, true)
}

fn library(s: &str) -> String {
    // The input is valid UTF-8 and only ASCII separators may change.
    host_path(s.as_bytes()).into_os_string().into_string().unwrap()
}

pub(crate) fn number(s: &str) -> Result<u64> {
    let n = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else {
        s.parse()
    };
    n.map_err(|_| format!("invalid number: {s}"))
}

pub(crate) fn sized_number<T: TryFrom<u64>>(s: &str) -> Result<T> {
    T::try_from(number(s)?).map_err(|_| format!("number too large: {s}"))
}

fn version(s: &str) -> Result<(u16, u16)> {
    let (major, minor) = s.split_once('.').unwrap_or((s, "0"));
    let parse = |val: &str| val.parse().map_err(|_| format!("invalid version: {s}"));
    Ok((parse(major)?, parse(minor)?))
}

pub(crate) fn sizes(s: &str) -> Result<(u64, u64)> {
    let (reserve, commit) = s.split_once(',').unwrap_or((s, "4096"));
    Ok((number(reserve)?, number(commit)?))
}

pub(crate) fn alignment(s: &str) -> Result<u32> {
    let n: u32 = sized_number(s)?;
    if !n.is_power_of_two() {
        return Err(format!("alignment is not a power of two: {s}"));
    }
    Ok(n)
}

fn pair(s: &str) -> Result<(String, String)> {
    match s.split_once('=') {
        Some((lhs, rhs)) if !lhs.is_empty() && !rhs.is_empty() => Ok((lhs.into(), rhs.into())),
        _ => Err(format!("expected NAME=VALUE, got {s}")),
    }
}

fn section(s: &str) -> Result<(String, u32)> {
    let Some((name, attrs)) = s.split_once(',').filter(|(n, a)| !n.is_empty() && !a.is_empty())
    else {
        return Err("expected NAME,FLAGS".into());
    };
    let mut flags = 0;
    for c in attrs.bytes() {
        flags |= match c.to_ascii_uppercase() {
            b'D' => IMAGE_SCN_MEM_DISCARDABLE,
            b'E' => IMAGE_SCN_MEM_EXECUTE,
            b'K' => IMAGE_SCN_MEM_NOT_CACHED,
            b'P' => IMAGE_SCN_MEM_NOT_PAGED,
            b'R' => IMAGE_SCN_MEM_READ,
            b'S' => IMAGE_SCN_MEM_SHARED,
            b'W' => IMAGE_SCN_MEM_WRITE,
            _ => return Err(format!("invalid section attributes: {attrs}")),
        };
    }
    Ok((name.into(), flags))
}

impl Export {
    fn new(name: &str, alias: Option<&str>) -> Result<Self> {
        let target = alias.unwrap_or(name);
        if name.is_empty() || target.is_empty() {
            return Err("missing export name".into());
        }
        let forward_to = if alias.is_some() && target != name && target.contains('.') {
            Some(target.to_owned())
        } else {
            None
        };
        Ok(Self { name: name.into(), target: target.into(), forward_to, ..Self::default() })
    }

    /// An undecorated export such as alias=foo can resolve to ?foo@@YAHH@Z.
    /// The DLL exports alias, but C++ clients refer to ?alias@@YAHH@Z.
    pub fn set_mangled(&mut self, decorated: &[u8]) {
        let symbol = std::str::from_utf8(decorated)
            .unwrap_or_else(|_| fatal!("invalid UTF-8 in C++ export: {}", display(decorated)));
        let Some((_, suffix)) = symbol.split_once('@') else { return };
        let name = self.import_symbol.as_deref().unwrap_or(&self.name);
        self.undecorate = self.import_symbol.is_none();
        self.import_symbol = Some(format!("?{name}@{suffix}"));
        self.target = symbol.into();
    }

    fn attribute(&mut self, s: &str) -> Result<()> {
        if let Some(n) = s.strip_prefix('@') {
            if self.ordinal.is_some() {
                return Err("multiple ordinals for one export".into());
            }
            self.ordinal = Some(
                n.parse::<u16>()
                    .ok()
                    .filter(|&n| n != 0)
                    .ok_or_else(|| format!("invalid export ordinal: {s}"))?,
            );
        } else if s.eq_ignore_ascii_case("noname") {
            self.noname = true;
        } else if s.eq_ignore_ascii_case("data") {
            self.data = true;
        } else if s.eq_ignore_ascii_case("private") {
            self.private = true;
        } else if s.eq_ignore_ascii_case("constant") {
            self.constant = true;
        } else {
            return Err(format!("unknown export attribute: {s}"));
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if self.noname && self.ordinal.is_none() {
            return Err(format!("NONAME requires an ordinal for {}", self.name));
        }
        Ok(())
    }

    fn export_as(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err("empty EXPORTAS name".into());
        }
        self.import_symbol = Some(std::mem::replace(&mut self.name, name.into()));
        Ok(())
    }

    fn parse(s: &str) -> Result<Self> {
        let mut parts = s.split(',');
        let names = parts.next().unwrap();
        let mut export = match names.split_once('=') {
            Some((name, target)) => Self::new(name, Some(target))?,
            None => Self::new(names, None)?,
        };
        while let Some(attribute) = parts.next() {
            if attribute.eq_ignore_ascii_case("exportas") {
                export.export_as(parts.next().ok_or("missing EXPORTAS name")?)?;
                if parts.next().is_some() {
                    return Err("EXPORTAS must be the last attribute".into());
                }
                break;
            }
            export.attribute(attribute)?;
        }
        export.check()?;
        Ok(export)
    }
}

fn read_def_file(path: &Path, args: &mut Args) -> Result<()> {
    let data = must_read(path);
    repro::record(path, data);
    let bytes = decode_text(data).map_err(|e| format!("{}: {e}", path.display()))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{}: invalid UTF-8", path.display()))?;
    parse_def(text, args).map_err(|e| format!("{}:{e}", path.display()))
}

// A .def file uses ';' for comments and treats '=' and ',' as
// separate tokens, even without surrounding whitespace.
fn tokenize_def_line(mut line: &str) -> Result<Vec<&str>> {
    if line.contains('\0') {
        return Err("NUL byte in module definition".into());
    }
    let mut words = Vec::new();
    loop {
        line = line.trim_start();
        match line.as_bytes().first() {
            None | Some(b';') => return Ok(words),
            Some(b'"') => {
                let (word, rest) = line[1..].split_once('"').ok_or("unterminated quoted name")?;
                words.push(word);
                line = rest;
            }
            Some(b'=' | b',') => {
                words.push(&line[..1]);
                line = &line[1..];
            }
            _ => {
                let end = line.find([' ', '\t', ';', ',', '=', '"']).unwrap_or(line.len());
                words.push(&line[..end]);
                line = &line[end..];
            }
        }
    }
}

fn parse_def(text: &str, args: &mut Args) -> Result<()> {
    let mut in_exports = false;
    for (i, line) in text.trim_end_matches('\0').lines().enumerate() {
        let words = tokenize_def_line(line).map_err(|e| format!("{}: {e}", i + 1))?;
        if words.is_empty() {
            continue;
        }
        let quoted = line.trim_start().starts_with('"');
        parse_def_line(&words, quoted, args, &mut in_exports)
            .map_err(|e| format!("{}: {e}", i + 1))?;
    }
    Ok(())
}

fn parse_def_line(
    words: &[&str],
    quoted: bool,
    args: &mut Args,
    in_exports: &mut bool,
) -> Result<()> {
    let key = if quoted { "" } else { words[0] };
    let rest = &words[1..];
    match key {
        "EXPORTS" => {
            *in_exports = true;
            parse_def_exports(rest, args)?;
            return Ok(());
        }
        "LIBRARY" | "NAME" => {
            let mut tail = rest;
            if let [name, r @ ..] = rest
                && *name != "BASE"
            {
                let mut path = PathBuf::from(*name);
                if path.extension().is_none() {
                    path.set_extension(if key == "LIBRARY" { "dll" } else { "exe" });
                }
                args.module_name = Some(path.to_string_lossy().into_owned());
                if args.output.as_os_str().is_empty() {
                    args.output = path;
                }
                tail = r;
            }
            match tail {
                [] => (),
                ["BASE", "=", addr] => args.image_base = Some(number(addr)?),
                _ => return Err(format!("invalid {key} directive")),
            }
        }
        "VERSION" => {
            let [s] = rest else {
                return Err("expected VERSION major[.minor]".into());
            };
            args.version = version(s)?;
        }
        "STACKSIZE" | "HEAPSIZE" => {
            let size = if key == "STACKSIZE" { &mut args.stack } else { &mut args.heap };
            match rest {
                [reserve] => size.0 = number(reserve)?,
                [reserve, ",", commit] => *size = (number(reserve)?, number(commit)?),
                _ => return Err(format!("expected {key} reserve[,commit]")),
            }
        }
        _ if *in_exports => return parse_def_exports(words, args),
        _ => return Err(format!("unknown directive: {}", words[0])),
    }
    *in_exports = false;
    Ok(())
}

fn parse_def_exports(mut words: &[&str], args: &mut Args) -> Result<()> {
    while let [name, rest @ ..] = words {
        if *name == "=" || *name == "," {
            return Err("expected an export name".into());
        }
        let alias = match rest {
            ["=", "=", ..] => return Err("unsupported export alias '=='".into()),
            ["=", target, r @ ..] => {
                words = r;
                Some(*target)
            }
            ["="] => return Err(format!("missing alias for {name}")),
            _ => {
                words = rest;
                None
            }
        };
        let mut export = Export::new(name, alias)?;
        while let [attr, r @ ..] = words {
            match *attr {
                "@" => {
                    let Some((&n, tail)) = r.split_first() else {
                        return Err(format!("missing ordinal for {name}"));
                    };
                    export.attribute(&format!("@{n}"))?;
                    words = tail;
                    continue;
                }
                "DATA" | "PRIVATE" | "CONSTANT" | "NONAME" => export.attribute(attr)?,
                s if s.starts_with('@') && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit) => {
                    export.attribute(s)?
                }
                "EXPORTAS" => {
                    let Some((&name, tail)) = r.split_first() else {
                        return Err("missing EXPORTAS name".into());
                    };
                    export.export_as(name)?;
                    words = tail;
                    break;
                }
                _ => break,
            }
            words = r;
        }
        export.check()?;
        args.directives.exports.push(export);
    }
    Ok(())
}

fn required(value: Option<&str>) -> Result<&str> {
    value.filter(|v| !v.is_empty()).ok_or_else(|| "missing argument".into())
}

fn boolean(value: Option<&str>) -> Result<bool> {
    match value {
        None => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("no") => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("yes") => Ok(true),
        Some(v) => Err(format!("expected YES or NO, got {v}")),
    }
}

impl Directives {
    pub(crate) fn parse_subsystem(&mut self, s: &str) -> Result<()> {
        let (name, ver) = s.split_once(',').map_or((s, None), |(n, v)| (n, Some(v)));
        self.subsystem = Some(match name.to_ascii_lowercase().as_str() {
            "default" => None,
            "console" => Some(IMAGE_SUBSYSTEM_WINDOWS_CUI),
            "windows" => Some(IMAGE_SUBSYSTEM_WINDOWS_GUI),
            "native" => Some(IMAGE_SUBSYSTEM_NATIVE),
            "posix" => Some(IMAGE_SUBSYSTEM_POSIX_CUI),
            "efi_application" => Some(IMAGE_SUBSYSTEM_EFI_APPLICATION),
            "efi_boot_service_driver" => Some(IMAGE_SUBSYSTEM_EFI_BOOT_SERVICE_DRIVER),
            "efi_runtime_driver" => Some(IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER),
            "efi_rom" => Some(IMAGE_SUBSYSTEM_EFI_ROM),
            "boot_application" => Some(IMAGE_SUBSYSTEM_WINDOWS_BOOT_APPLICATION),
            _ => return Err(format!("unknown subsystem: {name}")),
        });
        self.subsystem_version = ver.map(version).transpose()?;
        Ok(())
    }

    /// Return false for options that are not valid in .drectve. In
    /// particular, an object cannot nominate an output file or read an
    /// arbitrary response file.
    fn parse(&mut self, key: &str, value: Option<&str>) -> Result<bool> {
        match key {
            "defaultlib" => self.default_libs.push(library(required(value)?)),
            "nodefaultlib" if value.is_none() => self.no_default_libs = true,
            "nodefaultlib" | "disallowlib" => self.excluded_libs.push(library(required(value)?)),
            "aligncomm" => {
                let (name, power) =
                    required(value)?.rsplit_once(',').ok_or("expected symbol,alignment")?;
                let align =
                    1u32.checked_shl(sized_number(power)?).ok_or("invalid common alignment")?;
                self.common_alignments.push((name.into(), align));
            }
            "include" => self.includes.push(required(value)?.into()),
            "alternatename" => self.alternate_names.push(pair(required(value)?)?),
            "failifmismatch" => self.fail_if_mismatch.push(pair(required(value)?)?),
            "export" => self.exports.push(Export::parse(required(value)?)?),
            "merge" => {
                let (from, to) = pair(required(value)?)?;
                for s in [&from, &to] {
                    if matches!(s.as_str(), ".rsrc" | ".reloc") {
                        return Err(format!("cannot merge {s} with any section"));
                    }
                }
                self.merges.entry(from.into_bytes()).or_insert(to.into_bytes());
            }
            "section" => {
                let (name, flags) = section(required(value)?)?;
                self.section_flags.insert(name.into_bytes(), flags);
            }
            "entry" => self.entry = Some(required(value)?.into()),
            "subsystem" => self.parse_subsystem(required(value)?)?,
            "stack" => self.stack = Some(sizes(required(value)?)?),
            "release" if value.is_none() => self.checksum = true,
            "manifestdependency" => self.manifest_dependencies.push(required(value)?.into()),
            // Compiler hints and features meaningful only for other targets.
            "editandcontinue" | "guardsym" | "throwingnew" | "inferasanlibs" => (),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn directive(data: &[u8], d: &mut Directives, exports: &mut HashSet<String>) -> Result<()> {
    let Some((&(b'/' | b'-'), option)) = data.split_first() else {
        return Err("expected a linker option".into());
    };
    let raw = std::str::from_utf8(option).map_err(|_| "invalid UTF-8 in directive")?;
    if raw.contains('\0') {
        return Err("NUL byte in directive".into());
    }
    let (key, value) = raw.split_once(':').map_or((raw, None), |(k, v)| (k, Some(v)));

    // dllexport on an inline function can emit the same directive in
    // thousands of objects. Compare the entire argument since aliases
    // with the same public name can refer to different symbols.
    if key.eq_ignore_ascii_case("export") {
        let arg = required(value)?;
        if !exports.contains(arg) {
            d.exports.push(Export::parse(arg)?);
            exports.insert(arg.to_owned());
        }
    } else if key.eq_ignore_ascii_case("exclude-symbols") {
        // LLVM (e.g. Rust) emits this MinGW directive to keep a symbol
        // out of the automatic exports of a DLL. It is not an MSVC
        // command-line option, so handle it here rather than in parse().
        d.exclude_symbols.extend(
            required(value)?.split([',', ':']).filter(|s| !s.is_empty()).map(str::to_owned),
        );
    } else if key.eq_ignore_ascii_case("subsystem") {
        // Unlike repeated CLI options, a directive can change the
        // subsystem while keeping the previous directive's version.
        let previous = d.subsystem_version;
        d.parse_subsystem(required(value)?)?;
        d.subsystem_version = d.subsystem_version.or(previous);
    } else if !d.parse(&key.to_ascii_lowercase(), value)? {
        return Err("unsupported option in .drectve".into());
    }
    Ok(())
}

pub fn parse_directives(
    data: &[u8],
    filename: impl std::fmt::Display,
    exports: &mut HashSet<String>,
) -> Result<(Directives, Vec<String>)> {
    let mut d = Directives::default();
    let mut errors = Vec::new();
    let bytes = decode_text(data).map_err(|err| format!("{filename}: .drectve: {err}"))?;
    for token in split_args(&bytes) {
        if let Err(err) = directive(&token, &mut d, exports) {
            errors.push(format!("{filename}: {}: {err}", display(&token)));
        }
    }
    Ok((d, errors))
}

pub(crate) fn version_string() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match mold_common::GIT_HASH {
        Some(hash) => format!("mold {version} ({hash}; compatible with link.exe)"),
        None => format!("mold {version} (compatible with link.exe)"),
    }
}

fn show_help(show_options: bool) -> ! {
    out!("{}", version_string());
    if show_options {
        out!("{HELP}");
    }
    std::process::exit(0)
}

/// The switch name is case-insensitive. The value following the first colon,
/// which often contains a drive letter and another colon, is case-sensitive.
pub(crate) fn option(arg: &OsStr) -> Option<(&[u8], Option<&[u8]>)> {
    let s = arg.as_encoded_bytes();
    let (&prefix, rest) = s.split_first()?;
    if !matches!(prefix, b'/' | b'-') || rest.is_empty() {
        return None;
    }
    let (name, value) = if let Some(long) = s.strip_prefix(b"--") {
        split_once(long, b'=').map_or((long, None), |(k, v)| (k, Some(v)))
    } else {
        split_once(rest, b':').map_or((rest, None), |(k, v)| (k, Some(v)))
    };

    // Permit absolute Unix input paths, even ones that do not exist yet.
    if prefix == b'/' && (name.contains(&b'/') || name.contains(&b'\\') || name.contains(&b'.')) {
        return None;
    }
    Some((name, value))
}

fn parse_uac(value: &str) -> Result<Option<(String, String)>> {
    if value.eq_ignore_ascii_case("no") {
        return Ok(None);
    }
    let mut level = "asInvoker".to_string();
    let mut access = "false".to_string();
    for word in value.split_ascii_whitespace() {
        let (k, v) = pair(word)?;
        let v = v.trim_matches(['\'', '"']);
        match k.to_ascii_lowercase().as_str() {
            "level" if matches!(v, "asInvoker" | "highestAvailable" | "requireAdministrator") => {
                level = v.into()
            }
            "uiaccess" if v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") => {
                access = v.to_ascii_lowercase()
            }
            _ => return Err(format!("invalid manifest UAC option: {word}")),
        }
    }
    Ok(Some((level, access)))
}

/// Resolve these after all arguments have been processed, including /def.
#[derive(Default)]
pub(crate) struct Overrides {
    lib: bool,
    repro: bool,
    repro_root: Option<PathBuf>,
    thin: bool,
    empty: bool,
    pub(crate) gc: Option<bool>,
    pub(crate) icf: Option<bool>,
    pub(crate) dynamic_base: Option<bool>,
    pub(crate) ts_aware: Option<bool>,
    default_manifest_id: bool,
    profile: bool,
    warnings: Vec<String>,
    pub(crate) fatal_warnings: bool,
}

impl Overrides {
    fn optimization(&mut self, args: &mut Args, options: &str) -> Result<()> {
        for opt in options.to_ascii_lowercase().split(',') {
            match opt {
                "ref" => self.gc = Some(true),
                "noref" => self.gc = Some(false),
                "icf" => self.icf = Some(true),
                "noicf" => self.icf = Some(false),
                "lbr" | "nolbr" | "nolldtailmerge" => (),
                "lldltojobs=all" => args.lto_jobs = 0,
                _ if opt.starts_with("lldltojobs=") => {
                    args.lto_jobs = sized_number(&opt[11..])?;
                    if args.lto_jobs > i32::MAX as usize {
                        return Err(format!("invalid LTO job count: {opt}"));
                    }
                }
                _ if opt.starts_with("icf=") => {
                    // mold iterates to convergence.
                    let _ = number(&opt[4..])?;
                    self.icf = Some(true);
                }
                _ if opt.starts_with("lldlto=") => {
                    args.lto_opt_level = sized_number(&opt[7..])?;
                    if args.lto_opt_level > 3 {
                        return Err(format!("invalid LTO optimization level: {opt}"));
                    }
                }
                _ => return Err(format!("unknown optimization: {opt}")),
            }
        }
        Ok(())
    }

    fn manifest(&mut self, value: Option<&str>) -> Result<Manifest> {
        self.default_manifest_id = false;
        let Some(value) = value else {
            return Ok(Manifest::SideBySide);
        };
        let lower = value.to_ascii_lowercase();
        match lower.as_str() {
            "no" => Ok(Manifest::No),
            "embed" => {
                self.default_manifest_id = true;
                Ok(Manifest::Embed(1))
            }
            s => match s.strip_prefix("embed,id=") {
                Some(id) => Ok(Manifest::Embed(sized_number(id)?)),
                None => Err(format!("invalid manifest option: {value}")),
            },
        }
    }
}

impl Args {
    pub(crate) fn new() -> Self {
        Self {
            stack: (1024 * 1024, 4096),
            heap: (1024 * 1024, 4096),
            section_align: 4096,
            file_align: 512,
            high_entropy_va: true,
            nx_compat: true,
            large_address_aware: true,
            allow_bind: true,
            allow_isolation: true,
            manifest_uac: Some(("asInvoker".into(), "false".into())),
            lto_opt_level: 2,
            ..Self::default()
        }
    }

    fn parse_option(&mut self, key: &[u8], raw: Option<&[u8]>, opts: &mut Overrides) -> Result<()> {
        let lower =
            std::str::from_utf8(key).map_err(|_| "invalid option name")?.to_ascii_lowercase();
        let key = lower.as_str();
        let path = || -> Result<PathBuf> {
            let v = raw.filter(|v| !v.is_empty()).ok_or("missing filename")?;
            Ok(host_path(v))
        };

        // Path arguments need not be UTF-8 on Unix.
        match key {
            "out" => self.output = path()?,
            "repro-root" => opts.repro_root = Some(path()?),
            "libpath" => self.libpaths.push(path()?),
            "wholearchive" => {
                if raw.is_none() {
                    self.whole_archive = true;
                } else {
                    // "foo /wholearchive:foo" names both foo.obj and
                    // foo.lib. Distinguish them before combining inputs.
                    let mut p = path()?;
                    if p.extension().is_none() && (cfg!(windows) || !p.is_file()) {
                        p.set_extension("lib");
                    }
                    self.whole_archive_files.push(p.clone());
                    self.inputs.push(p);
                }
            }
            "def" => self.def = Some(path()?),
            "implib" => self.implib = Some(path()?),
            "manifestfile" => self.manifest_file = Some(path()?),
            "manifestinput" => self.manifest_inputs.push(path()?),
            "pdb" => self.pdb = Some(path()?),
            "pdbsourcepath" => self.pdb_source_path = Some(path()?),
            "natvis" => self.natvis.push(path()?),
            "lldltocache" => self.thin_lto_cache = Some(path()?),
            "map" => self.map = Some(if raw.is_none() { PathBuf::new() } else { path()? }),
            _ => {
                let value = raw
                    .map(std::str::from_utf8)
                    .transpose()
                    .map_err(|_| "invalid UTF-8 in option")?;
                self.parse_switch(key, value, opts)?;
            }
        }
        Ok(())
    }

    fn parse_switch(&mut self, key: &str, value: Option<&str>, opts: &mut Overrides) -> Result<()> {
        if self.directives.parse(key, value)? {
            return Ok(());
        }
        match key {
            "?" | "??" | "help" => show_help(true),
            "version" | "v" if value.is_none() => show_help(false),
            "version" => self.version = version(required(value)?)?,
            "osversion" => self.os_version = Some(version(required(value)?)?),
            "machine" => {
                let machine = required(value)?;
                if !matches!(machine.to_ascii_lowercase().as_str(), "x64" | "amd64") {
                    return Err(format!("unsupported machine: {machine}"));
                }
            }
            "dll" if value.is_none() => self.dll = true,
            "lib" if value.is_none() => opts.lib = true,
            "llvmlibthin" if value.is_none() => opts.thin = true,
            "llvmlibempty" if value.is_none() => opts.empty = true,
            "delayload" => self.delay_loads.push(required(value)?.into()),
            "delay" => match required(value)?.to_ascii_lowercase().as_str() {
                "unload" => self.delay_unload = true,
                "nobind" => (),
                s => return Err(format!("unknown delay-load option: {s}")),
            },
            "noentry" if value.is_none() => self.no_entry = true,
            "noimplib" if value.is_none() => self.no_implib = true,
            "align" => self.section_align = alignment(required(value)?)?,
            "filealign" => self.file_align = alignment(required(value)?)?,
            "base" => self.image_base = Some(sizes(required(value)?)?.0),
            "heap" => self.heap = sizes(required(value)?)?,
            "timestamp" => self.timestamp = sized_number(required(value)?)?,
            "brepro" => self.timestamp = 0,
            "repro" if value.is_none() => opts.repro = true,
            "fixed" => self.fixed = boolean(value)?,
            "dynamicbase" => opts.dynamic_base = Some(boolean(value)?),
            "highentropyva" => self.high_entropy_va = boolean(value)?,
            "largeaddressaware" => self.large_address_aware = boolean(value)?,
            "nxcompat" => self.nx_compat = boolean(value)?,
            "tsaware" => opts.ts_aware = Some(boolean(value)?),
            "allowbind" => self.allow_bind = boolean(value)?,
            "allowisolation" => self.allow_isolation = boolean(value)?,
            "appcontainer" => self.app_container = boolean(value)?,
            "integritycheck" => self.integrity_check = boolean(value)?,
            "cetcompat" => self.cet_compat = boolean(value)?,
            "debug" => {
                for kind in value.unwrap_or("full").to_ascii_lowercase().split(',') {
                    match kind {
                        "none" => self.debug = false,
                        "full" | "ghash" | "noghash" => self.debug = true,
                        "fastlink" => {
                            opts.warnings.push("using /debug:full for /debug:fastlink".into());
                            self.debug = true;
                        }
                        "nosymtab" | "nodwarf" => (),
                        _ => return Err(format!("unsupported debug option: {kind}")),
                    }
                }
            }
            "pdbaltpath" => self.pdb_alt_path = Some(required(value)?.into()),
            "pdbpagesize" => {
                let size = sized_number(required(value)?)?;
                if !matches!(size, 4096 | 8192 | 16384 | 32768) {
                    return Err(format!("unsupported PDB page size: {size}"));
                }
                self.pdb_page_size = Some(size);
            }
            "debugtype" if required(value)?.eq_ignore_ascii_case("cv") => (),
            "manifest" => self.manifest = opts.manifest(value)?,
            "manifestuac" => self.manifest_uac = parse_uac(required(value)?)?,
            "opt" => opts.optimization(self, required(value)?)?,
            "profile" => opts.profile = true,
            "mllvm" => self.mllvm.push(required(value)?.to_owned()),
            "threads" | "thread-count" => {
                let n = sized_number(required(value)?)?;
                if n == 0 {
                    return Err("thread count must be positive".into());
                }
                self.thread_count = Some(n);
            }
            "no-threads" => self.thread_count = Some(1),
            "verbose" => self.verbose = true,
            "stats" if value.is_none() => {
                self.stats = true;
                Counter::enable();
            }
            "time" | "perf" => self.perf = true,
            "wx" => opts.fatal_warnings = boolean(value)?,
            "color-diagnostics" => error::set_color(match value.unwrap_or("always") {
                "always" => true,
                "auto" => std::io::stderr().is_terminal(),
                "never" => false,
                s => return Err(format!("invalid color mode: {s}")),
            }),
            "no-color-diagnostics" => error::set_color(false),
            "call-graph-profile-sort" if required(value)?.eq_ignore_ascii_case("no") => (),
            "prefetch-inputs" => (),
            "lldignoreenv" | "nologo" | "link" | "noexp" | "ignoreidl" | "fastfail" => (),
            // Always do a full link. LLVM bitcode is recognized by its magic.
            "incremental" | "ilk" | "ltcg" | "ltcgout" => (),
            // Accepted compiler compatibility flags.
            "ignore" | "errorreport" | "safeseh" | "pdbcompress" | "novcfeature" | "tlbid"
            | "tlbout" => (),
            "errorlimit" | "functionpadmin" | "lldltocachepolicy" | "mapinfo" | "swaprun" => {
                opts.warnings.push(format!("ignoring unsupported /{key}"));
            }
            "guard" => {
                for flag in required(value)?.to_ascii_lowercase().split(',') {
                    match flag {
                        "no" => {
                            self.guard_cf = false;
                            self.guard_longjmp = false;
                            self.guard_ehcont = false;
                        }
                        "cf" | "longjmp" => {
                            self.guard_cf = true;
                            self.guard_longjmp = true;
                        }
                        "ehcont" => {
                            self.guard_cf = true;
                            self.guard_ehcont = true;
                        }
                        "nolongjmp" => self.guard_longjmp = false,
                        "noehcont" => self.guard_ehcont = false,
                        _ => return Err(format!("unsupported /guard option: {flag}")),
                    }
                }
            }
            key => return Err(format!("unsupported option /{key}")),
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, opts: Overrides) -> Result<()> {
        error::set_fatal_warnings(opts.fatal_warnings);
        for warning in opts.warnings {
            warn!("{warning}");
        }
        self.entry = self.directives.entry.take();
        self.subsystem = self.directives.subsystem.take().flatten();
        self.subsystem_version = self.directives.subsystem_version.take();
        self.checksum = std::mem::take(&mut self.directives.checksum);
        if let Some(stack) = self.directives.stack.take() {
            self.stack = stack;
        }
        if (opts.thin || opts.empty) && !opts.lib {
            return Err("/llvmlibthin and /llvmlibempty require /lib".into());
        }
        // A DLL consisting solely of forwarded exports needs no object
        // files. A bare /def or /lib /def still requests an import library.
        let no_entry_dll = self.dll && self.no_entry && !opts.lib;
        if let Some(path) = self.def.clone() {
            // For lib.exe, /out names the import library. The .def
            // basename supplies both defaults, and a LIBRARY directive
            // changes only the DLL name recorded by the short imports.
            if opts.lib && self.inputs.is_empty() {
                let name = Path::new(path.file_name().ok_or("cannot infer DLL name")?);
                self.implib = Some(if self.output.as_os_str().is_empty() {
                    name.with_extension("lib")
                } else {
                    std::mem::take(&mut self.output)
                });
                self.output = name.with_extension("dll");
            }
            read_def_file(&path, self)?;
            if self.inputs.is_empty() && !no_entry_dll {
                return self.import_library(&path);
            }
        }
        if opts.lib {
            if self.dll || self.def.is_some() {
                return Err("/lib cannot combine object files with /dll or /def".into());
            }
            if self.inputs.is_empty() {
                if !opts.empty {
                    return Err("no input files".into());
                }
                if self.output.as_os_str().is_empty() {
                    return Err("an empty library requires /out".into());
                }
            }
            self.output_kind = OutputKind::Archive { thin: opts.thin };
            return Ok(());
        }
        if self.no_entry && !self.dll {
            return Err("/noentry requires /dll".into());
        }
        if self.fixed && opts.dynamic_base == Some(true) {
            return Err("/fixed is incompatible with /dynamicbase".into());
        }
        self.dynamic_base = opts.dynamic_base.unwrap_or(!self.fixed);
        self.ts_aware = opts.ts_aware.unwrap_or(!self.dll);
        self.gc = opts.gc.unwrap_or(!self.debug || opts.profile);
        self.icf = opts.icf.unwrap_or(self.gc && !opts.profile);
        if self.inputs.is_empty() && (!no_entry_dll || self.directives.exports.is_empty()) {
            return Err("no input files".into());
        }
        if self.output.as_os_str().is_empty() {
            let input = self.inputs.first().or(self.def.as_ref());
            let Some(first) = input.and_then(|p| p.file_name()) else {
                return Err("cannot infer output filename, specify /out".into());
            };
            self.output = Path::new(first).with_extension(if self.dll { "dll" } else { "exe" });
        }
        if self.map.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
            self.map = Some(self.output.with_extension("map"));
        }
        if opts.default_manifest_id && self.dll {
            self.manifest = Manifest::Embed(2);
        }
        if !self.manifest_inputs.is_empty() && !matches!(self.manifest, Manifest::Embed(_)) {
            return Err("/manifestinput requires /manifest:embed".into());
        }
        if self.debug {
            let pdb = self.pdb.get_or_insert_with(|| self.output.with_extension("pdb"));
            self.pdb_alt_path = Some(if let Some(alt) = &self.pdb_alt_path {
                expand_pdb_path(alt, pdb, &self.output)
            } else {
                let abs =
                    std::path::absolute(&*pdb).map_err(|e| format!("{}: {e}", pdb.display()))?;
                mold_common::path::clean_path(&abs).to_string_lossy().into_owned()
            });
        } else {
            self.pdb = None;
            self.pdb_alt_path = None;
        }
        Ok(())
    }

    /// With a module-definition file alone, generate an import library
    /// without requiring the exported symbols to be defined in this link.
    fn import_library(&mut self, def: &Path) -> Result<()> {
        self.output_kind = OutputKind::ImportLibrary;
        if self.no_implib {
            return Err("/noimplib would suppress the only output".into());
        }
        if self.output.as_os_str().is_empty() {
            let path = self.implib.as_deref().unwrap_or(def);
            let name = path.file_name().ok_or("cannot infer DLL name")?;
            self.output = Path::new(name).with_extension("dll");
        }
        if self.module_name.is_none() {
            let name = self.output.file_name().ok_or("cannot infer DLL name")?;
            self.module_name =
                Some(Path::new(name).with_extension("dll").to_string_lossy().into_owned());
        }
        self.implib.get_or_insert_with(|| self.output.with_extension("lib"));
        Ok(())
    }
}

/// rustc passes /PDBALTPATH:%_PDB% to keep absolute build paths out of
/// executables. Respect Windows separators even in cross links.
fn expand_pdb_path(mut value: &str, pdb: &Path, output: &Path) -> String {
    let base = pdb.to_string_lossy();
    let basename = base.rsplit(['/', '\\']).next().unwrap();
    let ext = output.extension().unwrap_or_default().to_string_lossy();
    let mut out = String::new();
    while let Some((left, tail)) = value.split_once('%')
        && let Some((name, rest)) = tail.split_once('%')
    {
        out.push_str(left);
        if name.eq_ignore_ascii_case("_PDB") {
            out.push_str(basename);
            value = rest;
        } else if name.eq_ignore_ascii_case("_EXT") {
            out.push_str(&ext);
            value = rest;
        } else {
            out.push('%');
            value = tail;
        }
    }
    out.push_str(value);
    out
}

fn parse(argv: &[OsString], use_env: bool) -> Result<Args> {
    let mut args = Args::new();
    let mut opts = Overrides::default();
    let mut positional = false;
    let (argv, use_env) = expand_args(argv, use_env);
    for arg in &argv {
        if !positional {
            if arg == "--" {
                positional = true;
                continue;
            }
            if let Some((name, value)) = option(arg) {
                args.parse_option(name, value, &mut opts)
                    .map_err(|err| format!("{}: {err}", arg.to_string_lossy()))?;
                continue;
            }
        }
        args.inputs.push(host_path(arg.as_encoded_bytes()));
    }
    if use_env && let Some(lib) = std::env::var_os("LIB") {
        for dir in lib.as_encoded_bytes().split(|&c| c == b';') {
            if !dir.is_empty() {
                args.libpaths.push(host_path(dir));
            }
        }
    }
    if opts.repro_root.is_none()
        && (opts.repro || std::env::var_os("MOLD_REPRO").is_some_and(|v| !v.is_empty()))
    {
        args.repro = Some(argv);
    }
    repro::init(args.repro.is_some(), opts.repro_root.take());
    args.finish(opts)?;
    Ok(args)
}

/// Parse the complete command line, including argv[0].
pub fn parse_args(argv: &[OsString]) -> Args {
    parse(&argv[1..], true).unwrap_or_else(|e| fatal!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(argv: &[&str]) -> Result<Args> {
        let argv: Vec<_> = argv.iter().map(OsString::from).collect();
        parse(&argv, false)
    }

    #[test]
    fn rustc_command_line() {
        let a = options(&[
            "/NOLOGO",
            r"C:\Temp Dir\symbols.o",
            r".\libcore.rlib",
            "/defaultlib:msvcrt",
            "/NXCOMPAT",
            r"/OUT:C:\Temp Dir\mold.exe",
            "/OPT:REF,NOICF",
            "/DEBUG",
            "/PDBALTPATH:%_PDB%",
            "/natvis:libcore.natvis",
        ])
        .unwrap();
        assert_eq!(a.inputs.len(), 2);
        assert_eq!(a.inputs[0], Path::new(r"C:\Temp Dir\symbols.o"));
        assert_eq!(a.output, Path::new(r"C:\Temp Dir\mold.exe"));
        assert_eq!(a.directives.default_libs, ["msvcrt"]);
        assert!(a.debug && a.gc && a.nx_compat);
        assert!(!a.icf);
        assert_eq!(a.pdb.as_deref(), Some(Path::new(r"C:\Temp Dir\mold.pdb")));
        assert_eq!(a.pdb_alt_path.as_deref(), Some("mold.pdb"));
        assert_eq!(a.natvis, [Path::new("libcore.natvis")]);
    }

    #[test]
    fn pdb_alt_path_expansion() {
        let pdb = Path::new(r"C:\out\app.pdb");
        let output = Path::new(r"C:\out\app.exe");
        for (input, expected) in [
            (r"100%\%_PDB%", r"100%\app.pdb"),
            ("%%_PDB%", "%app.pdb"),
            (r"%UNKNOWN%\%_PDB%.%_ext%", r"%UNKNOWN%\app.pdb.exe"),
            ("%UNKNOWN%", "%UNKNOWN%"),
        ] {
            assert_eq!(expand_pdb_path(input, pdb, output), expected, "{input}");
        }
    }

    #[test]
    fn whole_archive_default_extension() {
        let a = options(&["input", "/wholearchive:input", "/wholearchive:other.a"]).unwrap();
        assert_eq!(a.inputs, [Path::new("input"), Path::new("input.lib"), Path::new("other.a")]);
        assert_eq!(a.whole_archive_files, [Path::new("input.lib"), Path::new("other.a")]);
    }

    #[test]
    fn paths_and_option_values_keep_case() {
        let a = options(&[
            "/tmp/foo.dir/Main.obj",
            "/Other.lib",
            "-LIBPATH:With Spaces",
            "/LiBpAtH:C:\\SDK\\Lib",
            "-wholearchive:Mine.LIB",
            "/SuBsYsTeM:CoNsOlE,6.01",
            "-entry:MyEntry",
            "-out:/Output.Dir/MyFile.exe",
            "--",
            "/threads:12",
        ])
        .unwrap();
        assert_eq!(a.inputs[0], Path::new("/tmp/foo.dir/Main.obj"));
        assert_eq!(a.inputs[1], Path::new("/Other.lib"));
        assert_eq!(a.inputs[2], Path::new("Mine.LIB"));
        assert_eq!(a.inputs[3].as_os_str(), OsStr::new("/threads:12"));
        assert_eq!(a.whole_archive_files, [Path::new("Mine.LIB")]);
        assert_eq!(a.libpaths, [Path::new("With Spaces"), Path::new(r"C:\SDK\Lib")]);
        assert_eq!(a.entry.as_deref(), Some("MyEntry"));
        assert_eq!(a.output, Path::new("/Output.Dir/MyFile.exe"));
        assert_eq!(a.os_version, None);
        assert_eq!(a.subsystem_version, Some((6, 1)));
        assert_eq!(a.subsystem, Some(IMAGE_SUBSYSTEM_WINDOWS_CUI));
    }

    #[test]
    fn debug_and_optimization_overrides() {
        for (flags, expected) in [
            (&[][..], (false, true, true)),
            (&["/debug"], (true, false, false)),
            (&["/debug", "/debug:none"], (false, true, true)),
            (&["/opt:ref", "/debug"], (true, true, true)),
            (&["/debug", "/opt:ICF=2"], (true, false, true)),
            (&["/opt:ref", "/opt:noref"], (false, false, false)),
            (&["/debug", "/opt:ref,noicf"], (true, true, false)),
        ] {
            let mut argv = vec!["input/Main.obj"];
            argv.extend_from_slice(flags);
            let a = options(&argv).unwrap();
            assert_eq!(a.output, Path::new("Main.exe"));
            assert_eq!((a.debug, a.gc, a.icf), expected, "{flags:?}");
            assert_eq!(a.pdb.is_some(), a.debug);
        }
    }

    #[test]
    fn control_flow_guard() {
        let a = options(&["/GuArD:CF", "a.obj"]).unwrap();
        assert!(a.guard_cf && a.guard_longjmp && !a.guard_ehcont);
        let a = options(&["/guard:cf,nolongjmp,ehcont", "a.obj"]).unwrap();
        assert!(a.guard_cf && !a.guard_longjmp && a.guard_ehcont);
        let a = options(&["/guard:cf,ehcont", "/guard:no", "a.obj"]).unwrap();
        assert!(!a.guard_cf && !a.guard_longjmp && !a.guard_ehcont);
    }

    #[test]
    fn image_options() {
        let a = options(&[
            "/stack:0x200000,0x2000",
            "/heap:65536",
            "/version:12.3",
            "/base:0x180000000",
            "/manifest:embed",
            "/manifestuac:level='requireAdministrator' uiAccess='true'",
            "/nOeNtry",
            "-dll",
            "/fixed",
            "/nxcompat:no",
            "/threads:1",
            "/opt:lldlto=3,lldltojobs=5",
            "-mllvm:-first",
            "/mllvm:-second",
            "Entry.obj",
        ])
        .unwrap();
        assert_eq!(a.stack, (0x200000, 0x2000));
        assert_eq!(a.heap, (65536, 4096));
        assert_eq!(a.version, (12, 3));
        assert_eq!(a.image_base, Some(0x180000000));
        assert_eq!(a.thread_count, Some(1));
        assert_eq!(a.lto_opt_level, 3);
        assert_eq!(a.lto_jobs, 5);
        assert_eq!(a.mllvm, ["-first", "-second"]);
        assert!(a.fixed && !a.dynamic_base && !a.nx_compat);
        assert_eq!(a.output, Path::new("Entry.dll"));
        assert_eq!(a.manifest, Manifest::Embed(2));
        assert_eq!(a.manifest_uac, Some(("requireAdministrator".into(), "true".into())));
    }

    #[test]
    fn embedded_directives() {
        let data = br#" /DEFAULTLIB:"My CRT.lib" /DisallowLib:other
            -alternatename:weak=Strong /INCLUDE:Force /failifmismatch:"RuntimeLibrary=MD"
            /EXPORT:Alias=KERNEL32.Sleep,@7,NONAME /export:Value,DATA,PRIVATE
            -exclude-symbols:hidden_one,hidden_two:hidden_three
            /merge:.CRT=.rdata /merge:.CRT=.other /section:.custom,w /section:.custom,er
            /manifestdependency:"type='win32' name='myAssembly'""#;
        let (d, errors) = parse_directives(data, "input.obj", &mut HashSet::new()).unwrap();
        assert!(errors.is_empty());
        assert_eq!(d.default_libs, ["My CRT.lib"]);
        assert_eq!(d.excluded_libs, ["other"]);
        assert_eq!(d.alternate_names, [("weak".into(), "Strong".into())]);
        assert_eq!(d.includes, ["Force"]);
        assert_eq!(d.fail_if_mismatch, [("RuntimeLibrary".into(), "MD".into())]);
        assert_eq!(d.exports[0].name, "Alias");
        assert_eq!(d.exports[0].forward_to.as_deref(), Some("KERNEL32.Sleep"));
        assert_eq!(d.exports[0].ordinal, Some(7));
        assert!(d.exports[0].noname);
        assert!(d.exports[1].data && d.exports[1].private);
        assert_eq!(d.exclude_symbols, ["hidden_one", "hidden_two", "hidden_three"]);
        assert_eq!(d.merges[b".CRT".as_slice()], b".rdata");
        assert_eq!(
            d.section_flags[b".custom".as_slice()],
            IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ
        );
        assert_eq!(d.manifest_dependencies, ["type='win32' name='myAssembly'"]);
    }

    #[test]
    fn repeated_export_directives() {
        let a = br#"/EXPORT:"api=one" /export:api=one /include:keep"#;
        let b = b"-Export:api=one /export:api=two /export:api=one,DATA /include:keep";
        let mut seen = HashSet::new();
        let (first, errors) = parse_directives(a, "a.obj", &mut seen).unwrap();
        assert!(errors.is_empty());
        let (second, errors) = parse_directives(b, "b.obj", &mut seen).unwrap();
        assert!(errors.is_empty());
        assert_eq!(first.exports.len(), 1);
        assert_eq!(first.exports[0].target, "one");
        assert_eq!(second.exports.len(), 2);
        assert_eq!(second.exports[0].target, "two");
        assert!(second.exports[1].data);
        assert_eq!(second.includes, ["keep"]);
    }

    #[test]
    fn directive_errors() {
        let data = b"/export:a,@0 /export:ok /export:b,BOGUS";
        let (d, errors) = parse_directives(data, "a.obj", &mut HashSet::new()).unwrap();
        assert_eq!(d.exports[0].name, "ok");
        assert_eq!(errors.len(), 2);
        assert!(errors[0].starts_with("a.obj: /export:a,@0:"));
        assert!(errors[1].starts_with("a.obj: /export:b,BOGUS:"));
    }

    #[test]
    fn malformed_options() {
        for bad in [
            "/threads:0",
            "/libpath:",
            "/machine:ARM64",
            "/noentry",
            "/entry",
            "/subsystem:bogus",
            "/filealign:3",
            "/stack:1,2,3",
            "/opt:lldlto=4",
            "/export:x,@65536",
            "/export:x,noname",
            "/export:x,exportas,",
            "/manifestinput:input.xml",
            "/opt:misspelled",
            "/manifest:embed,id=99999",
            "/merge:.reloc=.custom",
            "/driver",
            "/kernel",
            "/force:unresolved",
            "/dependentloadflag:0x800",
            "/exclude-symbols:foo",
        ] {
            assert!(options(&["a.obj", bad]).is_err(), "{bad}");
        }
        assert!(options(&["a.obj", "/fixed", "/dynamicbase"]).is_err());
        let mut d = Directives::default();
        let mut seen = HashSet::new();
        assert!(directive(b"/out:unwanted.exe", &mut d, &mut seen).is_err());
        assert!(directive(b"@file.rsp", &mut d, &mut seen).is_err());
    }

    #[test]
    fn export_as() {
        let e = Export::parse("foo,DATA,@5,EXPORTAS,exported_name").unwrap();
        assert_eq!(e.target, "foo");
        assert_eq!(e.name, "exported_name");
        assert_eq!(e.import_symbol.as_deref(), Some("foo"));
        assert_eq!(e.ordinal, Some(5));
        assert!(e.data);
    }

    #[test]
    fn archive() {
        let a = options(&["/lib", "dir/a.obj", "b.obj"]).unwrap();
        assert_eq!(a.output_kind, OutputKind::Archive { thin: false });
        let b = options(&["/LLVMLIBTHIN", "/lib", "/out:test.lib", "a.obj"]).unwrap();
        assert_eq!(b.output_kind, OutputKind::Archive { thin: true });
        assert_eq!(b.output, Path::new("test.lib"));
        assert!(options(&["/llvmlibthin", "a.obj"]).is_err());
        assert!(options(&["/lib", "/dll", "a.obj"]).is_err());
        assert!(options(&["/lib", "/llvmlibempty", "/out:test.lib"]).is_ok());
        assert!(options(&["/lib", "/llvmlibempty"]).is_err());
    }

    #[test]
    fn forwarder_without_objects() {
        let export = "/export:run=source.start";
        let args = options(&["/dll", "/noentry", export, "/out:relay.dll"]).unwrap();
        assert_eq!(args.output_kind, OutputKind::Image);
        assert!(options(&["/dll", "/noentry", export]).unwrap_err().contains("/out"));
        assert!(options(&["/dll", "/noentry", "/out:empty.dll"]).is_err());
    }

    #[test]
    fn import_only() {
        let mut a = Args::new();
        a.output = PathBuf::from("out/renamed.lib");
        a.module_name = Some("library.dll".into());
        a.import_library(Path::new("library.def")).unwrap();
        assert_eq!(a.output_kind, OutputKind::ImportLibrary);
        assert_eq!(a.implib.as_deref(), Some(Path::new("out/renamed.lib")));
        assert_eq!(a.module_name.as_deref(), Some("library.dll"));
        let mut b = Args::new();
        b.implib = Some(PathBuf::from("out/declared.lib"));
        b.import_library(Path::new("other.def")).unwrap();
        assert_eq!(b.module_name.as_deref(), Some("declared.dll"));
        assert_eq!(b.implib.as_deref(), Some(Path::new("out/declared.lib")));
    }

    #[test]
    fn nested_response_files() {
        let temp = std::env::temp_dir().join(format!("mold-coff-rsp-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let outer = temp.join("outer.rsp");
        let inner = temp.join("inner file.rsp");
        let text = format!("\u{feff}\"first.obj\"\r\n@\"{}\"\r\n/OUT:last.exe", inner.display());
        let data: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(&outer, data).unwrap();
        std::fs::write(&inner, "\u{feff}\"foo 1.obj\" /out:first.exe").unwrap();
        let a = options(&[&format!("@{}", outer.display()), "end.obj"]).unwrap();
        std::fs::remove_file(inner).unwrap();
        std::fs::remove_file(outer).unwrap();
        std::fs::remove_dir(temp).unwrap();
        assert_eq!(
            a.inputs,
            [Path::new("first.obj"), Path::new("foo 1.obj"), Path::new("end.obj")]
        );
        assert_eq!(a.output, Path::new("last.exe"));
    }

    fn split(s: &str) -> Vec<String> {
        split_args(s.as_bytes()).map(|s| String::from_utf8(s.into_owned()).unwrap()).collect()
    }

    #[test]
    fn windows_quotes() {
        assert_eq!(
            split(r#"/out:"my app.exe" "C:\src files\main.obj" "" test.lib"#),
            ["/out:my app.exe", r"C:\src files\main.obj", "", "test.lib"]
        );
        assert_eq!(
            split(r#"one"two "three "a""b" unclosed" xyz"#),
            ["onetwo three", "a\"b", "unclosed xyz"]
        );
        assert_eq!(split("\t/foo:bar\n\r\n\0 xyz\t"), ["/foo:bar", "xyz"]);
    }

    #[test]
    fn backslashes_before_quotes() {
        assert_eq!(
            split(r#""a\b" x\\y "foo\\" "x\\\"y" ab\"cd"#),
            [r"a\b", r"x\\y", "foo\\", "x\\\"y", "ab\"cd"]
        );
    }

    #[test]
    fn unicode_response_files() {
        let text = "/out:windows.exe 日本語.obj 𐀀.lib";
        let le: Vec<u8> =
            format!("\u{feff}{text}").encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> =
            format!("\u{feff}{text}").encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(&*decode_text(&le).unwrap(), text.as_bytes());
        assert_eq!(&*decode_text(&be).unwrap(), text.as_bytes());
        assert_eq!(&*decode_text(b"\xef\xbb\xbf/a").unwrap(), b"/a");
        assert!(decode_text(&le[..le.len() - 1]).is_err());
        assert!(decode_text(&[0xff, 0xfe, 0x00, 0xd8]).is_err());
    }

    #[test]
    fn quoted_arguments() {
        let mut out = Vec::new();
        let args = ["", "foo bar", r"C:\foo bar\", r#"a"b\"c\\"d"#, "a\tb", "資料"];
        for arg in args {
            append_argument(&mut out, arg.as_bytes());
        }
        assert!(split_args(&out).eq(args.map(str::as_bytes)));
    }

    #[test]
    fn module_definition() {
        let text = r#"
            LIBRARY "library name" BASE = 0x180000000
            STACKSIZE 65536, 4096
            HEAPSIZE 200000
            VERSION 2.13
            EXPORTS c_function @3 NONAME
                "has;semicolon" = ?foo@@YAXXZ @ 4 PRIVATE ; embedded ';'
                Alias=KERNEL32.Sleep Another=KERNEL32.#124
                variable DATA
                "NAME" CONSTANT
        "#;
        let mut a = Args::new();
        parse_def(text, &mut a).unwrap();
        assert_eq!(a.module_name.as_deref(), Some("library name.dll"));
        assert_eq!(a.output, Path::new("library name.dll"));
        assert_eq!(a.stack, (65536, 4096));
        assert_eq!(a.heap, (200000, 4096));
        assert_eq!(a.image_base, Some(0x180000000));
        assert_eq!(a.version, (2, 13));
        let e = &a.directives.exports;
        assert_eq!(e.len(), 6);
        assert_eq!(e[0].ordinal, Some(3));
        assert!(e[0].noname);
        assert_eq!(e[1].name, "has;semicolon");
        assert_eq!(e[1].target, "?foo@@YAXXZ");
        assert_eq!(e[1].ordinal, Some(4));
        assert!(e[1].private);
        assert_eq!(e[2].forward_to.as_deref(), Some("KERNEL32.Sleep"));
        assert_eq!(e[3].forward_to.as_deref(), Some("KERNEL32.#124"));
        assert!(e[4].data);
        assert_eq!(e[5].name, "NAME");
        assert!(e[5].constant);
    }

    #[test]
    fn malformed_definition() {
        for s in ["EXPORTS a =", "EXPORTS foo NONAME", "LIBRARY \"bad", "STACKSIZE 1,"] {
            assert!(parse_def(s, &mut Args::new()).is_err(), "{s}");
        }
    }
}
