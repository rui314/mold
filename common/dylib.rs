//! Load compiler plugins and keep them loaded for the rest of the link.

use std::ffi::{CStr, c_void};
use std::path::Path;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(handle: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
}

pub struct Library(*mut c_void);

impl Library {
    #[cfg(not(windows))]
    pub fn open(path: &Path) -> Result<Self, String> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let name = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        // SAFETY: name is NUL-terminated. Keep the handle for the process lifetime.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            // SAFETY: copy the diagnostic before another dynamic loader call.
            let err = unsafe { libc::dlerror() };
            if err.is_null() {
                return Err(format!("cannot load {}", path.display()));
            }
            return Err(unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned());
        }
        Ok(Self(handle))
    }

    #[cfg(windows)]
    pub fn open(path: &Path) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;

        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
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
            return Err(format!("cannot load {}: {err}", path.display()));
        }
        Ok(Self(handle))
    }

    /// # Safety
    /// F must be the C function pointer type of the named export.
    pub unsafe fn lookup<F: Copy>(&self, name: &CStr) -> Option<F> {
        #[cfg(not(windows))]
        // SAFETY: self holds a live handle and name is NUL-terminated.
        let addr = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        #[cfg(windows)]
        // SAFETY: self holds a live handle and name is NUL-terminated.
        let addr = unsafe { GetProcAddress(self.0, name.as_ptr()) };
        if addr.is_null() {
            return None;
        }
        assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
        // SAFETY: the caller supplies the correct function signature.
        Some(unsafe { std::mem::transmute_copy(&addr) })
    }
}
