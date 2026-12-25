//! Link-time optimization of LLVM bitcode for COFF.
//!
//! A bitcode file participates in archive extraction and symbol resolution
//! just like an object file. Most have an IR symbol table, which we read in
//! parallel with native symbol tables without loading LLVM or decoding IR.
//! Once we know which files are live, we ask libLTO to optimize them together
//! and return COFF objects, then resolve the symbols again with those objects
//! in place of the bitcode. All the linking of machine code is done by mold.
//!
//! Use the libLTO that belongs to the compiler. Set MOLD_LTO_LIBRARY to its
//! path if the default (LTO.dll on Windows) is missing or too old.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ops::Range;
use std::sync::{Mutex, MutexGuard, OnceLock};

use hashbrown::HashSet;
use mold_common::bytes::display;
use mold_common::endian::{read_ul16, read_ul32, read_ul64};
use mold_common::mem::leak_bytes;
use mold_common::{error, fatal};
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::coff::{FileType, get_file_type};
use crate::context::Context;
use crate::input_files::{Input, InputFile};
use crate::reader;
use crate::symbol::{Kind, NamedSymbol, Origin, SymbolId, SymbolTable};

type Handle = *mut c_void;
const LTO_CODEGEN_PIC_MODEL_DYNAMIC: u32 = 1;

#[cfg(not(windows))]
fn load_library() -> Result<Handle, String> {
    use std::os::unix::ffi::OsStrExt;

    let default = if cfg!(target_os = "macos") { "libLTO.dylib" } else { "libLTO.so" };
    let path = std::env::var_os("MOLD_LTO_LIBRARY").unwrap_or_else(|| default.into());
    let name = CString::new(path.as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: name is NUL-terminated. The handle stays open for the
    // process lifetime, so all function pointers below remain valid.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        // SAFETY: dlopen failed. Copy its diagnostic before another call.
        let err = unsafe { libc::dlerror() };
        let msg = if err.is_null() {
            format!("cannot load {}", path.to_string_lossy())
        } else {
            // SAFETY: the diagnostic returned by dlerror is NUL-terminated.
            unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
        };
        return Err(format!("LTO: {msg}. Set MOLD_LTO_LIBRARY to the path to {default}"));
    }
    Ok(handle)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
    fn GetProcAddress(handle: Handle, name: *const c_char) -> *mut c_void;
}

#[cfg(windows)]
fn load_library() -> Result<Handle, String> {
    use std::env::{current_exe, split_paths, var_os};
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    let path = if let Some(path) = var_os("MOLD_LTO_LIBRARY") {
        std::path::absolute(path).map_err(|e| format!("LTO: {e}"))?
    } else {
        let mut dirs = Vec::new();
        if let Ok(exe) = current_exe()
            && let Some(dir) = exe.parent()
        {
            dirs.push(dir.to_owned());
        }
        if let Some(path) = var_os("PATH") {
            dirs.extend(split_paths(&path).filter(|p| p.is_absolute()));
        }
        if let Some(vc) = var_os("VCINSTALLDIR") {
            dirs.push(PathBuf::from(vc).join("Tools/Llvm/x64/bin"));
        }
        if let Some(dir) = var_os("ProgramFiles") {
            dirs.push(PathBuf::from(dir).join("LLVM/bin"));
        }
        dirs.iter()
            .map(|dir| dir.join("LTO.dll"))
            .find(|file| file.is_absolute() && file.is_file())
            .ok_or("LTO: cannot find LTO.dll. Add LLVM's bin directory to PATH or set MOLD_LTO_LIBRARY")?
    };
    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // Search for dependencies in the plugin directory and the standard
    // safe search directories, never implicitly in the working directory.
    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x100;
    const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x1000;
    let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
    // SAFETY: name is a NUL-terminated absolute path. Keep the library
    // loaded for as long as the process uses these function pointers.
    let handle = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), flags) };
    if handle.is_null() {
        let err = std::io::Error::last_os_error();
        return Err(format!("LTO: cannot load {}: {err}", path.display()));
    }
    Ok(handle)
}

/// # Safety
/// `handle` must be a live library and `F` the C function pointer type
/// of the named export.
unsafe fn lookup<F: Copy>(handle: Handle, name: &CStr) -> Result<F, String> {
    #[cfg(not(windows))]
    // SAFETY: the handle is live and name is NUL-terminated.
    let addr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    #[cfg(windows)]
    // SAFETY: the handle is live and name is NUL-terminated.
    let addr = unsafe { GetProcAddress(handle, name.as_ptr()) };
    if addr.is_null() {
        return Err(format!("LTO: libLTO does not provide {}", name.to_string_lossy()));
    }
    assert_eq!(size_of::<F>(), size_of::<Handle>());
    // SAFETY: This is the function's C ABI per the caller's contract.
    Ok(unsafe { std::mem::transmute_copy(&addr) })
}

// Bind libLTO's C API at run time so that ordinary links need no LLVM
// installation. Keep the entry points and signatures from llvm-c/lto.h
// together.
macro_rules! api {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Plugin {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Plugin {
            fn load() -> Result<Self, String> {
                let handle = load_library()?;
                // SAFETY: load_library keeps the handle live for the process
                // lifetime. Each signature below matches the LLVM C API.
                unsafe {
                    Ok(Self {
                        $($name: lookup(handle, CStr::from_bytes_with_nul(
                            concat!(stringify!($name), "\0").as_bytes()
                        ).unwrap())?,)*
                    })
                }
            }
        }
    };
}

#[repr(C)]
struct ObjectBuffer {
    buffer: *const u8,
    size: usize,
}

api! {
    lto_get_version() -> *const c_char;
    lto_module_create_in_local_context(*const c_void, usize, *const c_char) -> Handle;
    lto_module_is_thinlto(Handle) -> bool;
    thinlto_create_codegen() -> Handle;
    thinlto_codegen_dispose(Handle);
    thinlto_codegen_set_pic_model(Handle, u32) -> bool;
    thinlto_codegen_set_cache_dir(Handle, *const c_char);
    thinlto_codegen_add_must_preserve_symbol(Handle, *const c_char, c_int);
    thinlto_codegen_add_cross_referenced_symbol(Handle, *const c_char, c_int);
    thinlto_codegen_add_module(Handle, *const c_char, *const c_char, c_int);
    thinlto_codegen_process(Handle);
    thinlto_module_get_num_objects(Handle) -> u32;
    thinlto_module_get_object(Handle, u32) -> ObjectBuffer;
    lto_get_error_message() -> *const c_char;
    lto_set_debug_options(*const *const c_char, c_int);
    lto_module_create_in_codegen_context(*const c_void, usize, *const c_char, Handle) -> Handle;
    lto_module_dispose(Handle);
    lto_module_get_num_symbols(Handle) -> u32;
    lto_module_get_symbol_attribute(Handle, u32) -> u32;
    lto_module_get_symbol_name(Handle, u32) -> *const c_char;
    lto_module_get_target_triple(Handle) -> *const c_char;
    lto_module_get_linkeropts(Handle) -> *const c_char;
    lto_codegen_create_in_local_context() -> Handle;
    lto_codegen_dispose(Handle);
    lto_codegen_set_pic_model(Handle, u32) -> bool;
    lto_codegen_add_module(Handle, Handle) -> bool;
    lto_codegen_add_must_preserve_symbol(Handle, *const c_char);
    lto_codegen_compile(Handle, *mut usize) -> *const c_void;
}

impl Plugin {
    fn version(&self) -> Option<u32> {
        // SAFETY: lto_get_version returns a static, NUL-terminated string.
        let version = unsafe { CStr::from_ptr((self.lto_get_version)()) }.to_str().ok()?;
        let (_, version) = version.split_once(" version ")?;
        version.split('.').next()?.parse().ok()
    }

    fn error(&self) -> String {
        // SAFETY: libLTO returns a NUL-terminated diagnostic or null.
        let msg = unsafe { (self.lto_get_error_message)() };
        if !msg.is_null() {
            // SAFETY: copy the diagnostic while access to libLTO is exclusive.
            let s = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
            if !s.is_empty() {
                return s.into_owned();
            }
        }
        "unknown libLTO error".into()
    }

    /// Use the C API's lazy module reader to recognize a ThinLTO summary.
    /// The generator has already initialized LLVM's target registry, so
    /// each worker can inspect its own module in an independent context.
    fn is_thin(&self, path: &str, data: &[u8]) -> Result<bool, String> {
        let name = CString::new(path).map_err(|e| e.to_string())?;
        // SAFETY: the thread-safe local-context API borrows both inputs
        // for the duration of the call and the lifetime of the module.
        unsafe {
            let m = (self.lto_module_create_in_local_context)(
                data.as_ptr().cast(),
                data.len(),
                name.as_ptr(),
            );
            if m.is_null() {
                return Err(format!("{path}: cannot read LLVM bitcode"));
            }
            let triple = CStr::from_ptr((self.lto_module_get_target_triple)(m)).to_bytes();
            let thin = check_target(triple)
                .map_err(|e| format!("{path}: {e}"))
                .map(|_| (self.lto_module_is_thinlto)(m));
            (self.lto_module_dispose)(m);
            thin
        }
    }

    fn set_options(&self, args: &Args) -> Result<(), String> {
        // LLVM's option parser is process-global. Set options only once
        // and before creating the target machine. Separate sections keep
        // /opt:ref and /opt:icf effective on the optimized objects too.
        static OPTIONS: OnceLock<Vec<CString>> = OnceLock::new();
        let mut options = vec![
            CString::new(format!("-O{}", args.lto_opt_level)).unwrap(),
            c"-function-sections".to_owned(),
            c"-data-sections".to_owned(),
        ];
        if args.lto_jobs != 0 {
            options.push(CString::new(format!("-threads={}", args.lto_jobs)).unwrap());
        }
        for arg in &args.mllvm {
            options.push(CString::new(arg.as_str()).map_err(|e| e.to_string())?);
        }
        if let Some(previous) = OPTIONS.get() {
            if *previous != options {
                return Err("LTO: cannot change LLVM options after code generation".into());
            }
        } else {
            let ptrs: Vec<_> = options.iter().map(|s| s.as_ptr()).collect();
            // SAFETY: we hold the lock. Each pointer names a NUL-terminated
            // argument and LLVM copies the array.
            unsafe { (self.lto_set_debug_options)(ptrs.as_ptr(), ptrs.len() as c_int) };
            OPTIONS.set(options).unwrap();
        }
        Ok(())
    }
}

struct Generator {
    plugin: &'static Plugin,
    handle: Handle,
    // libLTO has process-wide initialization, options and diagnostic state.
    // Parsing the on-disk symbol table needs neither this lock nor libLTO.
    _lock: MutexGuard<'static, ()>,
}

impl Drop for Generator {
    fn drop(&mut self) {
        // SAFETY: we own a non-null generator and all modules are disposed.
        unsafe { (self.plugin.lto_codegen_dispose)(self.handle) }
    }
}

impl Generator {
    fn new(args: Option<&Args>) -> Result<Self, String> {
        static LOCK: Mutex<()> = Mutex::new(());
        static PLUGIN: OnceLock<Result<Plugin, String>> = OnceLock::new();
        let lock = LOCK.lock().unwrap();
        let plugin = PLUGIN.get_or_init(Plugin::load).as_ref().map_err(Clone::clone)?;

        if let Some(args) = args {
            plugin.set_options(args)?;
        }

        // SAFETY: no preconditions, and we hold the lock until disposal.
        let handle = unsafe { (plugin.lto_codegen_create_in_local_context)() };
        if handle.is_null() {
            return Err(format!("LTO: {}", plugin.error()));
        }
        Ok(Self { plugin, handle, _lock: lock })
    }

    fn with_module<T>(
        &self,
        path: &str,
        data: &[u8],
        f: impl FnOnce(Handle) -> Result<T, String>,
    ) -> Result<T, String> {
        let p = self.plugin;
        let name = CString::new(path).map_err(|e| e.to_string())?;
        // SAFETY: the bitcode, name and generator live through module
        // disposal. The module is created in this generator's context.
        unsafe {
            let m = (p.lto_module_create_in_codegen_context)(
                data.as_ptr().cast(),
                data.len(),
                name.as_ptr(),
                self.handle,
            );
            if m.is_null() {
                return Err(format!("{path}: cannot read LLVM bitcode: {}", p.error()));
            }
            let result = f(m);
            (p.lto_module_dispose)(m);
            result
        }
    }
}

pub struct Module {
    pub symbols: Vec<NamedSymbol>,
    pub directives: &'static [u8],
}

const BITCODE: &[u8] = b"BC\xc0\xde";
const WRAPPER: &[u8] = b"\xde\xc0\x17\x0b";

/// LLVM also accepts a wrapper with an offset and size of the bitstream.
fn bitcode(mut data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(WRAPPER) {
        let hdr = data.get(..20)?;
        let offset = read_ul32(&hdr[8..]) as usize;
        let size = read_ul32(&hdr[12..]) as usize;
        data = data.get(offset..)?.get(..size)?;
    }
    (data.starts_with(BITCODE) && data.len() > 4 && data.len().is_multiple_of(4)).then_some(data)
}

pub fn supports(triple: &[u8]) -> bool {
    triple.starts_with(b"x86_64-")
        && triple.split(|&b| b == b'-').any(|s| matches!(s, b"windows" | b"win32" | b"mingw32"))
}

pub fn check_target(triple: &[u8]) -> Result<(), String> {
    if supports(triple) {
        return Ok(());
    }
    let target = String::from_utf8_lossy(triple);
    Err(format!("expected x86-64 Windows bitcode, got '{target}'"))
}

/// LLVM's BitcodeWriter::writeBlob uses the same abbreviation for the
/// symbol and string tables. The first 24 bits define a record (literal 1,
/// blob) and use that abbreviation. The blob size follows in VBR6, then
/// the data at the next word boundary.
fn read_blob(data: &[u8]) -> Option<&[u8]> {
    data.strip_prefix(b"\x12\x03\x94")?;
    let mut size = 0u64;
    for i in 0..7 {
        let bit = 24 + 6 * i;
        let byte = bit / 8;
        let group = read_ul16(data.get(byte..byte + 2)?) >> (bit % 8);
        size |= u64::from(group & 31) << (5 * i);
        if group & 32 == 0 {
            let start = (bit + 6).div_ceil(32) * 4;
            return data.get(start..)?.get(..usize::try_from(size).ok()?);
        }
    }
    None
}

/// Skip all top-level blocks other than SYMTAB and STRTAB by their word
/// counts. In LLVM-produced files the block id and new code width always
/// fit in the first VBR8 and VBR4 groups, respectively.
fn read_tables(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut data = data.strip_prefix(BITCODE)?;
    let mut symtab = None;
    let mut strtab = None;
    while !data.is_empty() {
        let header = data.get(..8)?;
        let code = read_ul32(header);
        if code & 3 != 1 || code >> 2 & 0x80 != 0 || code >> 10 >= 8 {
            return None;
        }
        let size = (read_ul32(&header[4..]) as usize).checked_mul(4)?;
        let (block, rest) = data[8..].split_at_checked(size)?;
        match code >> 2 & 0x7f {
            23 if code >> 10 == 3 => strtab = read_blob(block),
            25 if code >> 10 == 3 => symtab = read_blob(block),
            _ => {}
        }
        data = rest;
    }
    Some((symtab?, strtab?))
}

fn read_string(data: &[u8], strtab: &'static [u8]) -> Option<&'static [u8]> {
    let offset = read_ul32(data) as usize;
    let size = read_ul32(&data[4..]) as usize;
    strtab.get(offset..)?.get(..size)
}

/// The producer string starts with LLVM_VERSION_STRING, which may have a
/// vendor suffix or be followed by a space and the LLVM revision.
fn producer_version(data: &'static [u8]) -> Option<u32> {
    let (symtab, strtab) = read_tables(data)?;
    let version = read_string(symtab.get(4..12)?, strtab)?;
    std::str::from_utf8(version.split(|&b| b == b'.').next()?).ok()?.parse().ok()
}

/// Reading the table directly avoids decoding IR for unused archive
/// members. It also gives us the sizes of COMMON symbols, which the
/// libLTO C API omits. ThinLTO needs the largest size across all inputs.
///
/// Versions 3 and 4 of llvm/Object/IRSymtab.h have the same header and
/// symbol layout. Version 4 widened CommonSize in the "uncommon" record.
fn read_symtab(data: &'static [u8]) -> Option<(&'static [u8], Module)> {
    let (symtab, strtab) = read_tables(data)?;
    let hdr = symtab.get(..76)?;
    let extra_size = match read_ul32(hdr) {
        3 => 24,
        4 => 28,
        _ => return None,
    };
    let triple = read_string(&hdr[44..], strtab)?;
    let directives = read_string(&hdr[60..], strtab)?;
    let start = read_ul32(&hdr[28..]) as usize;
    let count = read_ul32(&hdr[32..]) as usize;
    let records = symtab.get(start..)?.get(..count.checked_mul(24)?)?;
    let offset = read_ul32(&hdr[36..]) as usize;
    let num_extra = read_ul32(&hdr[40..]) as usize;
    let mut extra = symtab.get(offset..)?.get(..num_extra.checked_mul(extra_size)?)?;

    const HAS_UNCOMMON: u32 = 1 << 2;
    const UNDEFINED: u32 = 1 << 3;
    const WEAK: u32 = 1 << 4;
    const COMMON: u32 = 1 << 5;
    const INDIRECT: u32 = 1 << 6;
    const GLOBAL: u32 = 1 << 10;
    const FORMAT_SPECIFIC: u32 = 1 << 11;
    let mut symbols = Vec::with_capacity(count);
    for rec in records.as_chunks::<24>().0 {
        let flags = read_ul32(&rec[20..]);
        let uncommon = if flags & HAS_UNCOMMON != 0 {
            let (record, next) = extra.split_at_checked(extra_size)?;
            extra = next;
            Some(record)
        } else {
            None
        };
        if flags & (GLOBAL | FORMAT_SPECIFIC) != GLOBAL {
            continue;
        }
        let kind = if flags & UNDEFINED != 0 {
            if flags & WEAK != 0 { Kind::Optional } else { Kind::Undefined }
        } else if flags & COMMON != 0 {
            let size = if extra_size == 24 {
                read_ul32(uncommon?)
            } else {
                u32::try_from(read_ul64(uncommon?)).ok()?
            };
            Kind::Common(size)
        } else if read_ul32(&rec[16..]) != u32::MAX {
            // A COMDAT can have either strong or weak IR linkage.
            Kind::ComdatBitcode { alias: flags & INDIRECT != 0 }
        } else if flags & WEAK != 0 {
            Kind::WeakBitcode
        } else {
            Kind::Bitcode
        };
        symbols.push(NamedSymbol { name: read_string(rec, strtab)?, kind });
    }
    Some((triple, Module { symbols, directives }))
}

/// Read the complete module for bitcode that lacks a recognized symbol
/// table. libLTO's lazy local-context reader can omit llvm.linker.options.
fn read_with_liblto(path: &str, data: &[u8]) -> Result<(&'static [u8], Module), String> {
    let cg = Generator::new(None)?;
    let p = cg.plugin;
    cg.with_module(path, data, |m| {
        let mut symbols = Vec::new();
        // SAFETY: m is live, each index is in range and we save all names
        // and options before their backing storage in the module is freed.
        unsafe {
            for i in 0..(p.lto_module_get_num_symbols)(m) {
                let attr = (p.lto_module_get_symbol_attribute)(m, i);
                if attr & 0x3800 == 0x800 {
                    continue; // LTO_SYMBOL_SCOPE_INTERNAL
                }
                let kind = match attr & 0x700 {
                    0x100 | 0x300 if attr & 0x4000 != 0 => {
                        Kind::ComdatBitcode { alias: attr & 0x8000 != 0 } // LTO_SYMBOL_ALIAS
                    }
                    0x100 => Kind::Bitcode,
                    // The legacy API only reports the alignment. After
                    // codegen, the COFF symbol supplies the exact size.
                    0x200 => Kind::Common(1),
                    0x300 => Kind::WeakBitcode,
                    0x400 => Kind::Undefined,
                    0x500 => Kind::Optional,
                    _ => continue,
                };
                let name = CStr::from_ptr((p.lto_module_get_symbol_name)(m, i));
                let name = leak_bytes(name.to_bytes().to_vec());
                symbols.push(NamedSymbol { name, kind });
            }
            let opts = (p.lto_module_get_linkeropts)(m);
            let directives: &[u8] = if opts.is_null() {
                b""
            } else {
                leak_bytes(CStr::from_ptr(opts).to_bytes().to_vec())
            };
            let triple = CStr::from_ptr((p.lto_module_get_target_triple)(m)).to_bytes();
            Ok((leak_bytes(triple.to_vec()), Module { symbols, directives }))
        }
    })
}

/// Read external symbols and the equivalent of a native .drectve section.
pub fn parse(path: &str, data: &'static [u8]) -> Result<Module, String> {
    let (triple, module) = parse_lazy(path, data)?;
    check_target(triple)?;
    Ok(module)
}

/// Archive members may target another machine. Keep the triple with the
/// symbol table so we can check it only if the member is selected.
pub fn parse_lazy(path: &str, data: &'static [u8]) -> Result<(&'static [u8], Module), String> {
    let data = bitcode(data).ok_or_else(|| format!("{path}: invalid LLVM bitcode"))?;
    if let Some(info) = read_symtab(data) {
        return Ok(info);
    }
    // LLVM may omit the symbol table, and its on-disk format is versioned.
    // Let LLVM read the IR itself in these cases.
    read_with_liblto(path, data)
}

type BitcodeInput = (String, &'static [u8]);

fn compile_full(
    cg: &Generator,
    inputs: &[BitcodeInput],
    preserve: &[&[u8]],
) -> Result<Vec<u8>, String> {
    let p = cg.plugin;
    // SAFETY: cg.handle is a live generator and the model is valid.
    if unsafe { (p.lto_codegen_set_pic_model)(cg.handle, LTO_CODEGEN_PIC_MODEL_DYNAMIC) } {
        return Err(format!("LTO: {}", p.error()));
    }
    for (path, data) in inputs {
        cg.with_module(path, data, |m| {
            // SAFETY: m and cg use the same context. add_module transfers
            // the IR to cg but leaves the module handle for us to dispose.
            if unsafe { (p.lto_codegen_add_module)(cg.handle, m) } {
                return Err(format!("{path}: cannot merge LLVM bitcode: {}", p.error()));
            }
            Ok(())
        })?;
    }
    for &sym in preserve {
        let name = CString::new(sym).map_err(|_| "LTO: symbol name contains NUL")?;
        // SAFETY: cg is live, and libLTO copies this NUL-terminated name.
        unsafe { (p.lto_codegen_add_must_preserve_symbol)(cg.handle, name.as_ptr()) };
    }
    // SAFETY: a successful compilation returns a buffer of the reported
    // size, valid until we dispose of cg. Copy it into a native input.
    unsafe {
        let mut size = 0;
        let data = (p.lto_codegen_compile)(cg.handle, &mut size);
        if data.is_null() {
            return Err(format!("LTO: code generation failed: {}", p.error()));
        }
        Ok(std::slice::from_raw_parts(data.cast::<u8>(), size).to_vec())
    }
}

struct ThinGenerator<'a>(&'a Plugin, Handle);

impl Drop for ThinGenerator<'_> {
    fn drop(&mut self) {
        // SAFETY: we own the non-null ThinLTO generator.
        unsafe { (self.0.thinlto_codegen_dispose)(self.1) };
    }
}

fn compile_thin(
    p: &Plugin,
    inputs: &[BitcodeInput],
    preserve: &[&[u8]],
    cross: &[&[u8]],
    args: &Args,
) -> Result<Vec<Vec<u8>>, String> {
    // Identifiers are unique even when distinct archives have members
    // of the same name. libLTO borrows them through code generation.
    let mut ids = Vec::with_capacity(inputs.len());
    for (i, (path, _)) in inputs.iter().enumerate() {
        ids.push(CString::new(format!("{i}:{path}")).map_err(|e| e.to_string())?);
    }
    let mut cache = None;
    if let Some(path) = &args.thin_lto_cache {
        std::fs::create_dir_all(path)
            .map_err(|e| format!("LTO: cannot create cache {}: {e}", path.display()))?;
        cache = Some(CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?);
    }

    // SAFETY: all inputs, names and cache paths live until the ThinLTO
    // generator is disposed. Buffer lengths fit in the C API's int, and
    // each result is copied while its generator still owns the storage.
    unsafe {
        let handle = (p.thinlto_create_codegen)();
        if handle.is_null() {
            return Err(format!("ThinLTO: {}", p.error()));
        }
        let _guard = ThinGenerator(p, handle);
        if (p.thinlto_codegen_set_pic_model)(handle, LTO_CODEGEN_PIC_MODEL_DYNAMIC) {
            return Err(format!("ThinLTO: {}", p.error()));
        }
        if let Some(dir) = &cache {
            (p.thinlto_codegen_set_cache_dir)(handle, dir.as_ptr());
        }
        for &sym in preserve {
            let size = c_int::try_from(sym.len()).map_err(|_| "ThinLTO: symbol name too long")?;
            (p.thinlto_codegen_add_must_preserve_symbol)(handle, sym.as_ptr().cast(), size);
        }
        for &sym in cross {
            let size = c_int::try_from(sym.len()).map_err(|_| "ThinLTO: symbol name too long")?;
            (p.thinlto_codegen_add_cross_referenced_symbol)(handle, sym.as_ptr().cast(), size);
        }
        for ((path, data), id) in inputs.iter().zip(&ids) {
            let size = c_int::try_from(data.len())
                .map_err(|_| format!("{path}: ThinLTO module too large"))?;
            (p.thinlto_codegen_add_module)(handle, id.as_ptr(), data.as_ptr().cast(), size);
        }
        (p.thinlto_codegen_process)(handle);
        let count = (p.thinlto_module_get_num_objects)(handle);
        let mut objects = Vec::with_capacity(count as usize);
        for i in 0..count {
            let obj = (p.thinlto_module_get_object)(handle, i);
            if obj.size != 0 && !obj.buffer.is_null() {
                objects.push(std::slice::from_raw_parts(obj.buffer, obj.size).to_vec());
            }
        }
        if objects.is_empty() {
            return Err(format!("ThinLTO: no objects produced: {}", p.error()));
        }
        Ok(objects)
    }
}

fn compile(
    inputs: &[&InputFile],
    preserve: &[&[u8]],
    args: &Args,
    symbols: &SymbolTable,
) -> Result<Vec<Vec<u8>>, String> {
    let cg = Generator::new(Some(args))?;
    let p = cg.plugin;
    let reader = p.version();
    let classified: Vec<_> = inputs
        .par_iter()
        .map(|file| {
            let path = file.input.to_string();
            let ir =
                bitcode(file.input.data).ok_or_else(|| format!("{path}: invalid LLVM bitcode"))?;
            // LLVM reads bitcode from older releases. In the other direction
            // an old library may read the module but crash processing a
            // newer ThinLTO summary, so diagnose that combination up front.
            if let (Some(writer), Some(reader)) = (producer_version(ir), reader)
                && writer > reader
            {
                return Err(format!(
                    "{path}: LLVM {writer} bitcode requires a newer libLTO than LLVM {reader}. \
                     Set MOLD_LTO_LIBRARY to the matching library"
                ));
            }
            let is_thin = p.is_thin(&path, ir)?;
            Ok(((path, ir), is_thin))
        })
        .collect::<Result<_, _>>()?;

    let n_thin = classified.iter().filter(|(_, thin)| *thin).count();
    if args.verbose {
        mold_common::notice!("LTO: {} full, {n_thin} thin modules", inputs.len() - n_thin);
    }
    // A single Full LTO compilation sees every IR reference. There
    // is no need to walk the symbol tables again to find calls across
    // optimization boundaries.
    if n_thin == 0 {
        let modules: Vec<_> = classified.into_iter().map(|(input, _)| input).collect();
        return Ok(vec![compile_full(&cg, &modules, preserve)?]);
    }

    // An inline variable or function can be defined by both Full LTO
    // and ThinLTO without any undefined reference to it. In a mixed
    // link, find the definitions to keep external in both groups so
    // COMDAT selection can leave one copy in the program.
    let mut full_weak = HashSet::new();
    for (file, (_, thin)) in inputs.iter().zip(&classified) {
        if !*thin {
            let weak = file.global_symbols().filter(|(_, kind)| kind.is_coalescible_bitcode());
            full_weak.extend(weak.map(|(id, _)| id));
        }
    }

    let mut full_inputs = Vec::with_capacity(inputs.len() - n_thin);
    let mut thin_inputs = Vec::with_capacity(n_thin);
    let mut full_roots = Vec::new();
    let mut thin_roots = preserve.to_vec();
    let mut cross = Vec::new();
    for (file, (input, is_thin)) in inputs.iter().zip(classified) {
        // Full and ThinLTO must keep definitions visible to each other.
        // ThinLTO also needs references across its own modules, or it can
        // internalize a callee that it decided not to import or inline.
        for (id, kind) in file.global_symbols() {
            match kind {
                Kind::Undefined | Kind::Optional | Kind::Common(_) => {
                    if is_thin {
                        cross.push(symbols[id].name);
                    } else {
                        thin_roots.push(symbols[id].name);
                    }
                }
                kind if is_thin && kind.is_coalescible_bitcode() && full_weak.remove(&id) => {
                    full_roots.push(symbols[id].name);
                    thin_roots.push(symbols[id].name);
                }
                _ => (),
            }
        }
        if is_thin {
            thin_inputs.push(input);
        } else {
            full_inputs.push(input);
        }
    }
    let mut objects = Vec::new();
    if !full_inputs.is_empty() {
        full_roots.extend_from_slice(preserve);
        full_roots.extend_from_slice(&cross);
        objects.push(compile_full(&cg, &full_inputs, &full_roots)?);
    }
    objects.extend(compile_thin(p, &thin_inputs, &thin_roots, &cross, args)?);
    Ok(objects)
}

/// State retained across compilations. File and symbol IDs stay valid
/// when later rounds add more archives or replace the generated objects.
#[derive(Default)]
pub struct Lto {
    outputs: Range<usize>,
    preserve: Vec<&'static [u8]>,
}

impl Lto {
    // Decide whether a competing definition must remain visible to the
    // native linker. Diagnose conflicting definitions here before LLVM
    // can discard one of them. The COMDAT pass checks native duplicates.
    fn must_preserve<E: Target>(
        &self,
        ctx: &Context<E>,
        i: usize,
        id: SymbolId,
        kind: Kind,
    ) -> bool {
        let sym = &ctx.symbols[id];
        let Some(def) = sym.owner() else { return false };
        let j = def.file.index();
        let winner = &ctx.files[j];
        if i == j || self.outputs.contains(&j) || !(winner.alive || winner.replaced) {
            return false;
        }
        let other = def.kind(&ctx.files);
        if let (Kind::Bitcode, k) | (k, Kind::Bitcode) = (kind, other)
            && matches!(
                k,
                Kind::Bitcode | Kind::ComdatBitcode { .. } | Kind::Defined(..) | Kind::Absolute(_)
            )
        {
            sym.report_duplicate(winner, &ctx.files[i]);
        }

        // Keep preempted IR definitions visible to the native linker.
        // In particular a tentative definition may lose to an initializer
        // in another object. Otherwise LLVM can fold loads to zero.
        match (kind, other) {
            (Kind::Common(_), Kind::Common(_)) => !winner.is_lto_input(),
            (Kind::Common(_), _) => true,
            // /GR puts RTTI before the vftable and makes its symbol
            // an alias, whereas /GR- defines the table directly. If
            // ThinLTO internalizes the alias, another module can still
            // reference it, forcing a second compilation of every input.
            (Kind::ComdatBitcode { alias: a }, Kind::ComdatBitcode { alias: b }) => a != b,
            (a, b) => a.is_coalescible_bitcode() && !b.is_coalescible_bitcode(),
        }
    }

    // Find names visible outside the IR. The second component says
    // whether the current output needs to be regenerated. A reference
    // to an emitted definition only matters if we compile again anyway.
    fn roots<E: Target>(&self, ctx: &Context<E>) -> Vec<(SymbolId, bool)> {
        let keep = |id: SymbolId, generated: bool| {
            let id = match ctx.symbols[id].origin {
                Origin::LocalImport(target) => ctx.try_canonical(target)?,
                _ => id,
            };
            let i = ctx.symbols[id].owner()?.file.index();
            let owner = &ctx.files[i];
            // Calls between generated objects stay within the compilation.
            (owner.is_lto_input() || !generated && self.outputs.contains(&i))
                .then_some((id, owner.replaced))
        };

        let mut roots: Vec<_> = ctx
            .files
            .par_iter()
            .enumerate()
            .filter(|(_, f)| f.alive || f.replaced && f.is_lto_input())
            .flat_map_iter(|(i, f)| {
                let generated = self.outputs.contains(&i);
                let ir = f.is_lto_input();
                f.global_symbols().filter_map(move |(global, kind)| {
                    if kind.is_definition() {
                        if generated {
                            return None;
                        }
                        // A regular object's tentative definition may refer
                        // to an IR definition of the same name.
                        if !ir && matches!(kind, Kind::Common(_)) {
                            return keep(global, false);
                        }
                        return self.must_preserve(ctx, i, global, kind).then_some((global, true));
                    }
                    if f.replaced {
                        return None;
                    }
                    // LLVM sees the IR reference, but not a fallback
                    // from /alternatename or a local dllimport pointer.
                    // Let GC diagnose a cycle if a live relocation reaches it.
                    let id = ctx.try_canonical(global)?;
                    if ir && id == global && !ctx.symbols[global].name.starts_with(b"__imp_") {
                        return None;
                    }
                    keep(id, generated)
                })
            })
            .collect();
        error::checkpoint();
        roots.extend(ctx.resolution_roots().filter_map(|id| keep(ctx.try_canonical(id)?, false)));
        roots
    }

    /// Code generation can introduce a call to a runtime function (e.g.
    /// memset), selecting another library member. If that member needs a
    /// definition LLVM internalized, compile again with the extra reference.
    /// Each retry adds a new input or a new symbol to preserve.
    pub fn run<E: Target>(&mut self, ctx: &mut Context<E>) -> bool {
        let inputs: Vec<_> =
            ctx.files.iter().filter(|f| (f.alive || f.replaced) && f.is_lto_input()).collect();
        if inputs.is_empty() {
            return false;
        }
        let mut changed = inputs.iter().any(|f| f.alive);
        // As in ELF, mark each symbol once. libLTO treats these names
        // as a set. Only the order of modules affects symbol selection.
        for (id, retry) in self.roots(ctx) {
            let sym = &mut ctx.symbols[id];
            if !sym.lto_preserved {
                sym.lto_preserved = true;
                self.preserve.push(sym.name);
                changed |= retry;
            }
        }
        if !changed {
            return false;
        }

        if ctx.args.mingw {
            crate::mingw::prepare_lto_exports(
                &ctx.args,
                &ctx.files,
                &mut ctx.symbols,
                &mut self.preserve,
            );
        }

        let _t = ctx.timer("lto");
        let objs = compile(&inputs, &self.preserve, &ctx.args, &ctx.symbols)
            .unwrap_or_else(|e| fatal!("{e}"));

        // Keep the original IR definitions available for late references.
        // Superseded native outputs no longer participate in resolution.
        for (i, file) in ctx.files.iter_mut().enumerate() {
            if file.alive && (file.is_lto_input() || self.outputs.contains(&i)) {
                file.alive = false;
                file.replaced = true;
            }
        }
        let first = ctx.files.len();
        let jobs = objs.into_par_iter().enumerate().map(|(i, obj)| {
            let name = leak_bytes(format!("lto.{i}.obj").into_bytes());
            if !matches!(get_file_type(&obj), FileType::Object) {
                fatal!("{}: LTO did not produce a COFF object", display(name));
            }
            (Input { name, archive: None, data: leak_bytes(obj) }, true)
        });
        reader::parse_inputs(ctx, jobs);

        // ThinLTO can emit only the first of several tentative
        // definitions. COFF needs space for the largest one. While
        // the original symbol resolution is still available, carry
        // that size over to the generated COMMON.
        let (inputs, outputs) = ctx.files.split_at_mut(first);
        outputs.par_iter_mut().for_each(|file| {
            file.lto_output = true;
            if file.num_common_symbols == 0 {
                return;
            }
            for g in &mut file.globals {
                if let Kind::Common(size) = &mut g.kind
                    && let Some(def) = ctx.symbols[file.symbols[g.raw as usize]].owner()
                    && let Kind::Common(prev) = def.kind(inputs)
                {
                    *size = (*size).max(prev);
                }
            }
        });
        self.outputs = first..ctx.files.len();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitcode_wrapper() {
        let mut buf = Vec::from(WRAPPER);
        for n in [0u32, 20, 8, 0] {
            buf.extend(n.to_le_bytes());
        }
        buf.extend(BITCODE);
        buf.extend([0; 16]);
        assert_eq!(bitcode(&buf), Some(&buf[20..28]));
        assert!(bitcode(&buf[..27]).is_none());
        assert!(bitcode(&buf[..18]).is_none());
        buf[8..12].fill(0xff);
        assert!(bitcode(&buf).is_none());
        assert!(parse("bad.bc", BITCODE).is_err());
    }

    #[test]
    fn targets() {
        assert!(check_target(b"x86_64-pc-windows-msvc19.41.0").is_ok());
        assert!(check_target(b"aarch64-pc-windows-msvc").is_err());
        assert!(check_target(b"x86_64-unknown-linux-gnu").is_err());
    }

    /// Two small tables in the canonical encoding. Put the blob size in
    /// two VBR6 groups for the symbol table and one for the string table.
    fn sample(version: u32) -> Vec<u8> {
        let mut buf = Vec::from(BITCODE);
        // A 76-byte header, seven 24-byte symbols and one uncommon record.
        buf.extend(0x0c65u32.to_le_bytes());
        let (words, size) = if version == 3 { (70u32, 0x2c) } else { (71, 0x30) };
        buf.extend(words.to_le_bytes());
        buf.extend([0x12, 0x03, 0x94, size, 2, 0, 0, 0]);
        let mut hdr = [0u32; 19];
        hdr[0] = version;
        hdr[1..3].copy_from_slice(&[29, 2]);
        hdr[7..9].copy_from_slice(&[76, 7]);
        hdr[9..11].copy_from_slice(&[244, 1]);
        hdr[11..13].copy_from_slice(&[0, 14]);
        hdr[15..17].copy_from_slice(&[14, 10]);
        for field in hdr {
            buf.extend(field.to_le_bytes());
        }
        for (i, flags) in [0x400u32, 0x410, 0x424, 0x408, 0x418, 0, 0xc00].into_iter().enumerate() {
            for field in [24 + i as u32, 1, 0, 0, u32::MAX, flags] {
                buf.extend(field.to_le_bytes());
            }
        }
        buf.extend(17u32.to_le_bytes());
        buf.resize(12 + words as usize * 4, 0);
        buf.extend(0x0c5du32.to_le_bytes());
        buf.extend(10u32.to_le_bytes());
        buf.extend([0x12, 0x03, 0x94, 31]);
        buf.extend(b"x86_64-windows/include:aabcde23");
        buf.extend([0; 5]);
        buf
    }

    #[test]
    fn symbols_and_directives() {
        for version in [3, 4] {
            let data = sample(version).leak();
            assert_eq!(producer_version(data), Some(23));
            let (target, module) = read_symtab(data).unwrap();
            assert_eq!(target, b"x86_64-windows");
            assert_eq!(module.directives, b"/include:a");
            assert_eq!(module.symbols.len(), 5);
            let kinds = [
                Kind::Bitcode,
                Kind::WeakBitcode,
                Kind::Common(17),
                Kind::Undefined,
                Kind::Optional,
            ];
            for (i, sym) in module.symbols.iter().enumerate() {
                assert_eq!(sym.kind, kinds[i]);
                assert_eq!(sym.name, [b'a' + i as u8]);
            }
        }
    }

    #[test]
    fn bitcode_comdats() {
        // Give both a regular and a weak definition a COMDAT index.
        for version in [3, 4] {
            let mut data = sample(version);
            let first_symbol = 20 + 76;
            data[first_symbol + 16..first_symbol + 20].fill(0);
            data[first_symbol + 40..first_symbol + 44].fill(0);
            data[first_symbol + 20] |= 1 << 6; // FB_indirect
            let (_, module) = read_symtab(data.leak()).unwrap();
            assert_eq!(module.symbols[0].kind, Kind::ComdatBitcode { alias: true });
            assert_eq!(module.symbols[1].kind, Kind::ComdatBitcode { alias: false });
        }
    }

    #[test]
    fn invalid_tables() {
        assert!(read_symtab(sample(5).leak()).is_none());
        let data = sample(3).leak();
        for end in 0..data.len() {
            assert!(read_symtab(&data[..end]).is_none());
        }
        for offset in [8, 20 + 28, 20 + 32, 20 + 36, 20 + 40, 20 + 60, 20 + 76] {
            let mut buf = sample(3);
            buf[offset..offset + 4].fill(0xff);
            assert!(read_symtab(buf.leak()).is_none());
        }
    }
}
