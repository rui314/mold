//! Bind libLTO's C API at run time. Ordinary links do not need an LLVM
//! installation, and the plugin can match the compiler that produced the
//! bitcode regardless of the LLVM version used to build mold itself.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::{Mutex, MutexGuard, OnceLock};

use hashbrown::HashSet;
use mold_common::mem::leak_bytes;
use rayon::prelude::*;

use super::Module;
use crate::cmdline::Args;
use crate::input_files::InputFile;
use crate::symbol::{Kind, ParsedSymbol, SymbolTable};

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

// Keep the entry points and signatures from llvm-c/lto.h together.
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
            let thin = super::check_target(triple)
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

/// Read the complete module for bitcode that lacks a recognized symbol
/// table. libLTO's lazy local-context reader can omit llvm.linker.options.
pub(super) fn read(path: &str, data: &[u8]) -> Result<(&'static [u8], Module), String> {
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
                symbols.push(ParsedSymbol::new(name, symbols.len() as u32, kind));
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

type Input = (String, &'static [u8]);

fn full(cg: &Generator, inputs: &[Input], preserve: &[&[u8]]) -> Result<Vec<u8>, String> {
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

fn thin(
    p: &Plugin,
    inputs: &[Input],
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

pub(super) fn compile(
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
            let ir = super::bitcode(file.input.data)
                .ok_or_else(|| format!("{path}: invalid LLVM bitcode"))?;
            // LLVM reads bitcode from older releases. In the other direction
            // an old library may read the module but crash processing a
            // newer ThinLTO summary, so diagnose that combination up front.
            if let (Some(writer), Some(reader)) = (super::symtab::producer(ir), reader)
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
        return Ok(vec![full(&cg, &modules, preserve)?]);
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
        objects.push(full(&cg, &full_inputs, &full_roots)?);
    }
    objects.extend(thin(p, &thin_inputs, &thin_roots, &cross, args)?);
    Ok(objects)
}
