//! The GNU linker plugin interface used by GCC and LLVMgold.
//!
//! Claim IR files in command line order. Each file has an opaque
//! handle that the plugin returns to us to query the symbol resolutions
//! and the file contents. A file with no resolutions is an unselected
//! archive member. The plugin is process-global and not thread-safe.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::dylib::Library;
use crate::mapped_file::{MappedFile, must_open_file};
use crate::mem::leak;
use crate::{fatal, out, warn};

// Status codes.
const LDPS_OK: c_int = 0;
const LDPS_NO_SYMS: c_int = 1;
const LDPS_BAD_HANDLE: c_int = 2;

// Transfer vector tags.
const LDPT_NULL: c_int = 0;
const LDPT_LINKER_OUTPUT: c_int = 3;
const LDPT_OPTION: c_int = 4;
const LDPT_REGISTER_CLAIM_FILE_HOOK: c_int = 5;
const LDPT_REGISTER_ALL_SYMBOLS_READ_HOOK: c_int = 6;
const LDPT_REGISTER_CLEANUP_HOOK: c_int = 7;
const LDPT_ADD_SYMBOLS: c_int = 8;
const LDPT_GET_SYMBOLS: c_int = 9;
const LDPT_ADD_INPUT_FILE: c_int = 10;
const LDPT_MESSAGE: c_int = 11;
const LDPT_GET_INPUT_FILE: c_int = 12;
const LDPT_RELEASE_INPUT_FILE: c_int = 13;
const LDPT_ADD_INPUT_LIBRARY: c_int = 14;
const LDPT_OUTPUT_NAME: c_int = 15;
const LDPT_SET_EXTRA_LIBRARY_PATH: c_int = 16;
const LDPT_GET_VIEW: c_int = 18;
const LDPT_GET_INPUT_SECTION_COUNT: c_int = 19;
const LDPT_GET_INPUT_SECTION_TYPE: c_int = 20;
const LDPT_GET_INPUT_SECTION_NAME: c_int = 21;
const LDPT_GET_INPUT_SECTION_CONTENTS: c_int = 22;
const LDPT_UPDATE_SECTION_ORDER: c_int = 23;
const LDPT_ALLOW_SECTION_ORDERING: c_int = 24;
const LDPT_GET_SYMBOLS_V2: c_int = 25;
const LDPT_ALLOW_UNIQUE_SEGMENT_FOR_SECTIONS: c_int = 26;
const LDPT_UNIQUE_SEGMENT_FOR_SECTIONS: c_int = 27;
const LDPT_GET_SYMBOLS_V3: c_int = 28;
const LDPT_GET_INPUT_SECTION_ALIGNMENT: c_int = 29;
const LDPT_GET_INPUT_SECTION_SIZE: c_int = 30;
const LDPT_REGISTER_NEW_INPUT_HOOK: c_int = 31;
const LDPT_GET_WRAP_SYMBOLS: c_int = 32;
const LDPT_ADD_SYMBOLS_V2: c_int = 33;
const LDPT_GET_API_VERSION: c_int = 34;

// Output file types.
pub const LDPO_REL: c_int = 0;
pub const LDPO_EXEC: c_int = 1;
pub const LDPO_DYN: c_int = 2;
pub const LDPO_PIE: c_int = 3;

// Symbol kinds.
pub const LDPK_DEF: u8 = 0;
pub const LDPK_WEAKDEF: u8 = 1;
pub const LDPK_WEAKUNDEF: u8 = 3;
pub const LDPK_COMMON: u8 = 4;

// Symbol types.
pub const LDST_FUNCTION: u8 = 1;
pub const LDST_VARIABLE: u8 = 2;

// Symbol visibilities.
pub const LDPV_PROTECTED: i32 = 1;
pub const LDPV_INTERNAL: i32 = 2;
pub const LDPV_HIDDEN: i32 = 3;

// Symbol resolutions.
pub const LDPR_UNDEF: i32 = 1;
pub const LDPR_PREVAILING_DEF: i32 = 2;
pub const LDPR_PREVAILING_DEF_IRONLY: i32 = 3;
pub const LDPR_PREEMPTED_REG: i32 = 4;
pub const LDPR_PREEMPTED_IR: i32 = 5;
pub const LDPR_RESOLVED_IR: i32 = 6;
pub const LDPR_RESOLVED_EXEC: i32 = 7;
pub const LDPR_RESOLVED_DYN: i32 = 8;
pub const LDPR_PREVAILING_DEF_IRONLY_EXP: i32 = 9;

// Message levels.
const LDPL_INFO: c_int = 0;
const LDPL_WARNING: c_int = 1;

// Linker API versions.
const LAPI_V0: c_int = 0;
const LAPI_V1: c_int = 1;

#[repr(C)]
union TagData {
    val: c_int,
    ptr: *const c_void,
}

/// An entry of the transfer vector handed to `onload`.
#[repr(C)]
struct TagValue {
    tag: c_int,
    data: TagData,
}

impl TagValue {
    fn int(tag: c_int, val: c_int) -> Self {
        Self { tag, data: TagData { val } }
    }

    fn ptr(tag: c_int, ptr: *const c_void) -> Self {
        Self { tag, data: TagData { ptr } }
    }
}

#[repr(C)]
struct PluginInputFile {
    name: *const c_char,
    fd: c_int,
    offset: u64,
    filesize: u64,
    handle: *mut c_void,
}

#[repr(C)]
struct PluginSection {
    handle: *const c_void,
    shndx: u32,
}

#[cfg(target_endian = "little")]
#[repr(C)]
#[derive(Clone, Copy)]
struct SymbolKinds {
    def: u8,
    symbol_type: u8,
    section_kind: u8,
    padding: u8,
}

#[cfg(target_endian = "big")]
#[repr(C)]
#[derive(Clone, Copy)]
struct SymbolKinds {
    padding: u8,
    section_kind: u8,
    symbol_type: u8,
    def: u8,
}

#[repr(C)]
struct PluginSymbol {
    name: *mut c_char,
    version: *mut c_char,
    kinds: SymbolKinds,
    visibility: i32,
    size: u64,
    comdat_key: *mut c_char,
    resolution: i32,
}

type OnloadFn = unsafe extern "C" fn(*const TagValue) -> c_int;
type ClaimFileHandler = unsafe extern "C" fn(*const PluginInputFile, *mut c_int) -> c_int;
type Hook = unsafe extern "C" fn() -> c_int;
type NewInputHandler = unsafe extern "C" fn(*const PluginInputFile) -> c_int;

/// The hooks the plugin registers during `onload`.
#[derive(Default)]
struct Hooks {
    claim_file: Option<ClaimFileHandler>,
    all_symbols_read: Option<Hook>,
    cleanup: Option<Hook>,
    /// Whether the plugin speaks the GCC linker API v1, and hence
    /// supports `get_symbols_v3`.
    gcc_api_v1: bool,
}

/// A symbol the plugin reported for the file being claimed.
#[derive(Debug)]
pub struct ClaimedSymbol {
    pub name: Vec<u8>,
    pub comdat_key: Option<Vec<u8>>,
    pub def: u8,
    pub symbol_type: u8,
    pub visibility: i32,
    pub size: u64,
}

impl ClaimedSymbol {
    unsafe fn from_plugin(sym: &PluginSymbol) -> Self {
        let bytes = |p: *const c_char| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec();
        Self {
            name: bytes(sym.name),
            comdat_key: (!sym.comdat_key.is_null()).then(|| bytes(sym.comdat_key)),
            def: sym.kinds.def,
            symbol_type: sym.kinds.symbol_type,
            visibility: sym.visibility,
            size: sym.size,
        }
    }
}

/// A stable handle for the plugin. No callback needs access to the
/// linker's mutable context.
#[derive(Debug)]
pub struct Input {
    data: &'static [u8],
    symbols: Mutex<Vec<ClaimedSymbol>>,
    resolutions: OnceLock<Vec<i32>>,
}

impl Input {
    pub fn take_symbols(&self) -> Vec<ClaimedSymbol> {
        std::mem::take(&mut *self.symbols.lock().unwrap())
    }

    pub fn set_resolutions(&self, resolutions: Vec<i32>) {
        self.resolutions.set(resolutions).unwrap();
    }
}

// Global variables
// We store LTO-related information in global variables,
// as the LTO plugin is not thread-safe by design anyway.
static LOADED: AtomicBool = AtomicBool::new(false);
static HOOKS: Mutex<Hooks> = Mutex::new(Hooks {
    claim_file: None,
    all_symbols_read: None,
    cleanup: None,
    gcc_api_v1: false,
});

static OUTPUTS: Mutex<Vec<&'static MappedFile>> = Mutex::new(Vec::new());
static LINKER_VERSION: OnceLock<CString> = OnceLock::new();

/// The linker plugin's printf-like diagnostics callback.
unsafe extern "C" fn message(level: c_int, fmt: *const c_char, args: ...) -> c_int {
    #[cfg_attr(all(windows, target_env = "msvc"), link(name = "legacy_stdio_definitions"))]
    unsafe extern "C" {
        #[cfg_attr(windows, link_name = "_vsnprintf")]
        fn vsnprintf(
            buf: *mut c_char,
            size: usize,
            fmt: *const c_char,
            args: std::ffi::VaList<'_>,
        ) -> c_int;
    }

    let mut buf = [0; 1000];
    // SAFETY: the plugin supplies a printf format and its arguments.
    unsafe { vsnprintf(buf.as_mut_ptr(), buf.len(), fmt, args) };
    // _vsnprintf on Windows can truncate without writing a NUL.
    buf[buf.len() - 1] = 0;
    let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    match level {
        LDPL_INFO => out!("{msg}"),
        LDPL_WARNING => warn!("{msg}"),
        _ => fatal!("{msg}"),
    }
    LDPS_OK
}

unsafe extern "C" fn register_claim_file_hook(f: ClaimFileHandler) -> c_int {
    HOOKS.lock().unwrap().claim_file = Some(f);
    LDPS_OK
}

unsafe extern "C" fn register_all_symbols_read_hook(f: Hook) -> c_int {
    HOOKS.lock().unwrap().all_symbols_read = Some(f);
    LDPS_OK
}

unsafe extern "C" fn register_cleanup_hook(f: Hook) -> c_int {
    HOOKS.lock().unwrap().cleanup = Some(f);
    LDPS_OK
}

unsafe extern "C" fn add_symbols(
    handle: *mut c_void,
    nsyms: c_int,
    psyms: *const PluginSymbol,
) -> c_int {
    // An empty array may be passed as a null pointer, which from_raw_parts
    // does not accept even for a zero length.
    let syms: &[PluginSymbol] =
        if nsyms == 0 { &[] } else { unsafe { std::slice::from_raw_parts(psyms, nsyms as usize) } };
    // SAFETY: claim_file gave the plugin this handle.
    let input = unsafe { &*handle.cast::<Input>() };
    *input.symbols.lock().unwrap() =
        syms.iter().map(|s| unsafe { ClaimedSymbol::from_plugin(s) }).collect();
    LDPS_OK
}

/// Receives an object file the plugin compiled.
unsafe extern "C" fn add_input_file(path: *const c_char) -> c_int {
    // SAFETY: the plugin passes a NUL-terminated filename.
    let path = crate::bytes::os_str(unsafe { CStr::from_ptr(path) }.to_bytes());
    let mf = must_open_file(Path::new(""), path);
    mf.set_dependency(false);
    OUTPUTS.lock().unwrap().push(mf);
    LDPS_OK
}

unsafe extern "C" fn get_input_file(_handle: *const c_void, _file: *mut PluginInputFile) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn release_input_file(_handle: *const c_void) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn add_input_library(_path: *const c_char) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn set_extra_library_path(_path: *const c_char) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_view(handle: *const c_void, view: *mut *const c_void) -> c_int {
    // SAFETY: handles point to process-lifetime inputs allocated by claim_file.
    let input = unsafe { &*handle.cast::<Input>() };
    unsafe { *view = input.data.as_ptr().cast() };
    LDPS_OK
}

unsafe extern "C" fn get_input_section_count(_handle: *const c_void, _count: *mut c_int) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_input_section_type(_section: PluginSection, _ty: *mut c_int) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_input_section_name(
    _section: PluginSection,
    _name: *mut *mut c_char,
) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_input_section_contents(
    _section: PluginSection,
    _contents: *mut *const c_char,
    _len: *mut usize,
) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn update_section_order(_sections: *const PluginSection, _num: c_int) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn allow_section_ordering() -> c_int {
    LDPS_OK
}

unsafe extern "C" fn allow_unique_segment_for_sections() -> c_int {
    LDPS_OK
}

unsafe extern "C" fn unique_segment_for_sections(
    _name: *const c_char,
    _flags: u64,
    _align: u64,
    _sections: *const PluginSection,
    _num: c_int,
) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_input_section_alignment(
    _section: PluginSection,
    _align: *mut c_int,
) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_input_section_size(_section: PluginSection, _size: *mut u64) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn register_new_input_hook(_f: NewInputHandler) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_wrap_symbols(_num: *mut u64, _syms: *mut *const *const c_char) -> c_int {
    LDPS_OK
}

unsafe extern "C" fn get_symbols<const V2: bool>(
    handle: *const c_void,
    nsyms: c_int,
    psyms: *mut PluginSymbol,
) -> c_int {
    // SAFETY: handles point to process-lifetime inputs allocated by
    // claim_file. LLVMgold may pass null for a file without symbols.
    let input = unsafe { &*handle.cast::<Input>() };
    let syms = if nsyms == 0 {
        &mut []
    } else {
        unsafe { std::slice::from_raw_parts_mut(psyms, nsyms as usize) }
    };
    let Some(resolutions) = input.resolutions.get() else {
        for sym in syms {
            sym.resolution = LDPR_PREEMPTED_REG;
        }
        return LDPS_NO_SYMS;
    };
    if syms.len() != resolutions.len() {
        return LDPS_BAD_HANDLE;
    }
    for (sym, &r) in syms.iter_mut().zip(resolutions) {
        sym.resolution =
            if V2 && r == LDPR_PREVAILING_DEF_IRONLY_EXP { LDPR_PREVAILING_DEF } else { r };
    }
    LDPS_OK
}

unsafe extern "C" fn get_api_version(
    _plugin_identifier: *const c_char,
    _plugin_version: c_uint,
    minimal_api_supported: c_int,
    maximal_api_supported: c_int,
    linker_identifier: *mut *const c_char,
    linker_version: *mut *const c_char,
) -> c_int {
    if LAPI_V1 < minimal_api_supported {
        fatal!("LTO plugin does not support V0 or V1 API");
    }
    // The plugin reads the string after this function has returned
    unsafe {
        *linker_identifier = c"mold".as_ptr();
        *linker_version = LINKER_VERSION.get().unwrap().as_ptr();
    }
    if LAPI_V1 <= maximal_api_supported {
        HOOKS.lock().unwrap().gcc_api_v1 = true;
        return LAPI_V1;
    }
    LAPI_V0
}

pub fn load(path: &Path, options: &[Vec<u8>], output: &Path, kind: c_int, version: &str) {
    if LOADED.swap(true, Ordering::Relaxed) {
        return;
    }
    let lib = Library::open(path).unwrap_or_else(|e| fatal!("could not open plugin file: {e}"));
    // SAFETY: the GNU linker plugin API specifies the onload signature.
    let onload: OnloadFn = unsafe { lib.lookup(c"onload") }
        .unwrap_or_else(|| fatal!("failed to load plugin {}: missing onload", path.display()));
    LINKER_VERSION.set(CString::new(version).unwrap()).unwrap();

    // Strings in the transfer vector must outlive the plugin.
    let cstr = |s: &[u8]| CString::new(s).unwrap().into_raw() as *const c_void;
    let mut tv = vec![
        TagValue::ptr(LDPT_MESSAGE, message as *const c_void),
        TagValue::int(LDPT_LINKER_OUTPUT, kind),
    ];
    for opt in options {
        tv.push(TagValue::ptr(LDPT_OPTION, cstr(opt)));
    }
    tv.extend([
        TagValue::ptr(LDPT_REGISTER_CLAIM_FILE_HOOK, register_claim_file_hook as *const c_void),
        TagValue::ptr(
            LDPT_REGISTER_ALL_SYMBOLS_READ_HOOK,
            register_all_symbols_read_hook as *const c_void,
        ),
        TagValue::ptr(LDPT_REGISTER_CLEANUP_HOOK, register_cleanup_hook as *const c_void),
        TagValue::ptr(LDPT_ADD_SYMBOLS, add_symbols as *const c_void),
        TagValue::ptr(LDPT_GET_SYMBOLS, get_symbols::<true> as *const c_void),
        TagValue::ptr(LDPT_ADD_INPUT_FILE, add_input_file as *const c_void),
        TagValue::ptr(LDPT_GET_INPUT_FILE, get_input_file as *const c_void),
        TagValue::ptr(LDPT_RELEASE_INPUT_FILE, release_input_file as *const c_void),
        TagValue::ptr(LDPT_ADD_INPUT_LIBRARY, add_input_library as *const c_void),
        TagValue::ptr(LDPT_OUTPUT_NAME, cstr(output.as_os_str().as_encoded_bytes())),
        TagValue::ptr(LDPT_SET_EXTRA_LIBRARY_PATH, set_extra_library_path as *const c_void),
        TagValue::ptr(LDPT_GET_VIEW, get_view as *const c_void),
        TagValue::ptr(LDPT_GET_INPUT_SECTION_COUNT, get_input_section_count as *const c_void),
        TagValue::ptr(LDPT_GET_INPUT_SECTION_TYPE, get_input_section_type as *const c_void),
        TagValue::ptr(LDPT_GET_INPUT_SECTION_NAME, get_input_section_name as *const c_void),
        TagValue::ptr(LDPT_GET_INPUT_SECTION_CONTENTS, get_input_section_contents as *const c_void),
        TagValue::ptr(LDPT_UPDATE_SECTION_ORDER, update_section_order as *const c_void),
        TagValue::ptr(LDPT_ALLOW_SECTION_ORDERING, allow_section_ordering as *const c_void),
        TagValue::ptr(LDPT_ADD_SYMBOLS_V2, add_symbols as *const c_void),
        TagValue::ptr(LDPT_GET_SYMBOLS_V2, get_symbols::<true> as *const c_void),
        TagValue::ptr(
            LDPT_ALLOW_UNIQUE_SEGMENT_FOR_SECTIONS,
            allow_unique_segment_for_sections as *const c_void,
        ),
        TagValue::ptr(
            LDPT_UNIQUE_SEGMENT_FOR_SECTIONS,
            unique_segment_for_sections as *const c_void,
        ),
        TagValue::ptr(LDPT_GET_SYMBOLS_V3, get_symbols::<false> as *const c_void),
        TagValue::ptr(
            LDPT_GET_INPUT_SECTION_ALIGNMENT,
            get_input_section_alignment as *const c_void,
        ),
        TagValue::ptr(LDPT_GET_INPUT_SECTION_SIZE, get_input_section_size as *const c_void),
        TagValue::ptr(LDPT_REGISTER_NEW_INPUT_HOOK, register_new_input_hook as *const c_void),
        TagValue::ptr(LDPT_GET_WRAP_SYMBOLS, get_wrap_symbols as *const c_void),
        TagValue::ptr(LDPT_GET_API_VERSION, get_api_version as *const c_void),
        TagValue::int(LDPT_NULL, 0),
    ]);

    // SAFETY: the transfer vector is terminated by LDPT_NULL.
    let status = unsafe { onload(tv.as_ptr()) };
    if status != LDPS_OK {
        fatal!("LTO plugin's onload failed: {status}");
    }
}

pub fn supports_v3_api() -> bool {
    HOOKS.lock().unwrap().gcc_api_v1
}

/// The plugin API uses a C file descriptor even on Windows. In
/// particular a Win32 HANDLE cannot be passed to the plugin's read.
#[cfg(windows)]
fn open_file(path: &Path) -> c_int {
    use std::os::windows::ffi::OsStrExt;

    let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let flags = libc::O_RDONLY | libc::O_BINARY | libc::O_NOINHERIT;
    // SAFETY: name is NUL-terminated and O_CREAT isn't set.
    unsafe { libc::wopen(name.as_ptr(), flags) }
}

#[cfg(not(windows))]
fn open_file(path: &Path) -> c_int {
    use std::os::fd::IntoRawFd;

    std::fs::File::open(path)
        .unwrap_or_else(|err| {
            fatal!("cannot open {}: {}", path.display(), crate::error::strerror(&err))
        })
        .into_raw_fd()
}

/// offset is the start of the object within an archive, or zero for a
/// standalone object or thin archive member.
pub fn claim_file(path: &Path, offset: u64, data: &'static [u8]) -> Option<&'static Input> {
    let Some(claim) = HOOKS.lock().unwrap().claim_file else {
        fatal!("LTO plugin did not register a claim_file hook");
    };
    let fd = open_file(path);
    if fd < 0 {
        fatal!("cannot open {} for LTO", path.display());
    }
    let handle = leak(Input { data, symbols: Mutex::default(), resolutions: OnceLock::new() });
    let file = PluginInputFile {
        name: CString::new(path.as_os_str().as_encoded_bytes()).unwrap().into_raw(),
        fd,
        offset,
        filesize: data.len() as u64,
        handle: std::ptr::from_ref(handle) as *mut c_void,
    };
    let mut claimed = 0;
    // SAFETY: file describes an open file. The plugin calls add_symbols
    // synchronously before returning.
    let status = unsafe { claim(&raw const file, &raw mut claimed) };
    // SAFETY: we own the file descriptor.
    unsafe { libc::close(fd) };
    if status != LDPS_OK {
        fatal!("{}: LTO plugin's claim_file failed: {status}", path.display());
    }
    (claimed != 0).then_some(handle)
}

/// Calls get_symbols for the claimed inputs and add_input_file for
/// each object the plugin generates.
pub fn compile() -> Vec<&'static MappedFile> {
    let Some(run) = HOOKS.lock().unwrap().all_symbols_read else {
        fatal!("LTO plugin did not register an all_symbols_read hook");
    };
    // SAFETY: the plugin registered this hook during onload.
    let status = unsafe { run() };
    if status != LDPS_OK {
        fatal!("LTO: all_symbols_read_hook returns {status}");
    }
    std::mem::take(&mut *OUTPUTS.lock().unwrap())
}

/// Lets the plugin remove its temporary files.
pub fn cleanup() {
    let cleanup = HOOKS.lock().unwrap().cleanup.take();
    if let Some(cleanup) = cleanup {
        // SAFETY: a hook registered by the plugin.
        unsafe { cleanup() };
    }
}
