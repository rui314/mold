//! The preload library for `mold -run`. Interpose the exec and spawn
//! functions so invocations of ld run the linker in MOLD_PATH instead.
//! These functions can run in a child of vfork. Keep their temporary
//! storage on the stack and don't bring in Rust's runtime or allocator.

#![no_std]

use core::ffi::{CStr, VaList, c_char, c_int, c_void};
use core::mem::{MaybeUninit, transmute};
use core::ptr;
use libc::{pid_t, posix_spawn_file_actions_t, posix_spawnattr_t};

type Str = *const c_char;
type Vector = *const Str;

const MAX_PTRS: usize = 4096;
const MAX_PRELOAD: usize = 8192;

#[cfg(target_os = "freebsd")]
const PRELOAD: &[u8] = b"LD_PRELOAD_FDS=";
#[cfg(not(target_os = "freebsd"))]
const PRELOAD: &[u8] = b"LD_PRELOAD=";

// On older glibc and on Android, dlsym is in libdl.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[link(name = "dl")]
unsafe extern "C" {}

unsafe extern "C" {
    static mut environ: Vector;
    fn dprintf(fd: c_int, fmt: Str, ...) -> c_int;
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe { libc::abort() }
}

fn exec_error(error: c_int) -> c_int {
    unsafe {
        #[cfg(target_os = "linux")]
        let errno = libc::__errno_location();
        #[cfg(target_os = "android")]
        let errno = libc::__errno();
        #[cfg(target_os = "freebsd")]
        let errno = libc::__error();
        *errno = error;
    }
    -1
}

fn is_debug_enabled() -> bool {
    unsafe { !libc::getenv(c"MOLD_WRAPPER_DEBUG".as_ptr()).is_null() }
}

/// The caller supplies a NUL-terminated pathname, as to execve.
unsafe fn redirect(path: Str) -> Str {
    let path_bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
    match path_bytes.rsplit(|&c| c == b'/').next().unwrap() {
        b"ld" | b"ld.lld" | b"ld.gold" | b"ld.bfd" | b"ld.mold" => unsafe {
            let p = libc::getenv(c"MOLD_PATH".as_ptr());
            if p.is_null() {
                dprintf(2, c"MOLD_PATH is not set\n".as_ptr());
                libc::_exit(1);
            }
            p
        },
        _ => path,
    }
}

// mold passes this library to the command in a sealed memfd. Its number
// is in MOLD_WRAPPER_FD and the dynamic loader finds it via LD_PRELOAD
// (LD_PRELOAD_FDS on FreeBSD). Keep a mapping so we can restore it if
// the command closes the descriptor before starting another program.
#[derive(Clone, Copy)]
struct Wrapper {
    fd: c_int,
    image: *mut c_void,
    size: usize,
    item: [c_char; 32],
}

// Written once by the loader before the program starts.
static mut WRAPPER: Option<Wrapper> = None;

#[used]
#[unsafe(link_section = ".init_array")]
static INIT: unsafe extern "C" fn() = init;

unsafe extern "C" fn init() {
    unsafe {
        let value = libc::getenv(c"MOLD_WRAPPER_FD".as_ptr());
        if value.is_null() {
            return;
        }
        let fd = libc::atoi(value);
        let Some(size) = file_size(fd) else { return };
        let image = map(fd, size);
        if image == libc::MAP_FAILED {
            return;
        }
        let mut item = [0; 32];
        let fmt = if cfg!(target_os = "freebsd") { c"%d" } else { c"/proc/self/fd/%d" };
        libc::snprintf(item.as_mut_ptr(), item.len(), fmt.as_ptr(), fd);
        WRAPPER = Some(Wrapper { fd, image, size, item });
    }
}

fn file_size(fd: c_int) -> Option<usize> {
    let mut st = MaybeUninit::uninit();
    // SAFETY: fstat initializes st on success.
    unsafe {
        if libc::fstat(fd, st.as_mut_ptr()) != 0 {
            return None;
        }
        st.assume_init().st_size.try_into().ok()
    }
}

fn map(fd: c_int, size: usize) -> *mut c_void {
    unsafe { libc::mmap(ptr::null_mut(), size, libc::PROT_READ, libc::MAP_PRIVATE, fd, 0) }
}

const SEALS: c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;

impl Wrapper {
    /// Check that fd still refers to a sealed copy of this library.
    fn is_valid(&self) -> bool {
        unsafe {
            let seals = libc::fcntl(self.fd, libc::F_GET_SEALS);
            if seals == -1 || seals & SEALS != SEALS || file_size(self.fd) != Some(self.size) {
                return false;
            }
            let p = map(self.fd, self.size);
            if p == libc::MAP_FAILED {
                return false;
            }
            let same = libc::memcmp(p, self.image, self.size) == 0;
            libc::munmap(p, self.size);
            same
        }
    }

    /// F_DUPFD gives us the lowest free fd at or above the original
    /// number. Never overwrite another file that has taken its place.
    fn restore(&self) -> bool {
        let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
        unsafe {
            let name = c"mold-wrapper.so".as_ptr();
            #[cfg(target_os = "freebsd")]
            let fd = libc::memfd_create(name, flags);
            // glibc provides memfd_create only since 2.27.
            #[cfg(not(target_os = "freebsd"))]
            let fd = libc::syscall(libc::SYS_memfd_create, name, flags) as c_int;
            if fd < 0 {
                return false;
            }

            let mut copy = -1;
            if libc::write(fd, self.image, self.size) == self.size as isize
                && libc::fcntl(fd, libc::F_ADD_SEALS, SEALS | libc::F_SEAL_SEAL) == 0
            {
                if fd == self.fd {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == 0 {
                        return true;
                    }
                } else {
                    copy = libc::fcntl(fd, libc::F_DUPFD, self.fd);
                }
            }
            libc::close(fd);
            if copy != -1 && copy != self.fd {
                libc::close(copy);
            }
            if is_debug_enabled() {
                let fmt = if copy == self.fd {
                    c"mold-wrapper.so: restored descriptor %d\n"
                } else {
                    c"mold-wrapper.so: cannot restore descriptor %d\n"
                };
                dprintf(2, fmt.as_ptr(), self.fd);
            }
            copy == self.fd
        }
    }
}

/// Remove just our item, keeping each other item and its separator.
/// The buffer may hold more than one preload variable.
fn filter_preload(value: &[u8], item: &[u8], buf: &mut [u8]) -> Option<usize> {
    let mut used = 0;
    let mut append = |bytes: &[u8]| {
        let end = used + bytes.len();
        buf.get_mut(used..end)?.copy_from_slice(bytes);
        used = end;
        Some(())
    };
    append(PRELOAD)?;
    for field in value.split_inclusive(|&c| c == b':' || c == b' ') {
        let name = field.strip_suffix(b":").or_else(|| field.strip_suffix(b" ")).unwrap_or(field);
        if name != item {
            append(field)?;
        }
    }
    append(&[0])?;
    Some(used)
}

/// Pass the caller's environment straight through whenever possible.
/// None reports that the replacement environment would be too large.
unsafe fn with_env(envp: Vector, run: impl FnOnce(Vector) -> c_int) -> Option<c_int> {
    if let Some(wrapper) = unsafe { WRAPPER }
        && !envp.is_null()
        && !wrapper.is_valid()
        && !wrapper.restore()
    {
        // SAFETY: init wrote a NUL-terminated preload item. envp is the
        // caller's NUL-terminated array of C strings.
        let item = unsafe { CStr::from_ptr(wrapper.item.as_ptr()) };
        return unsafe { without_wrapper(envp, item.to_bytes(), run) };
    }
    Some(run(envp))
}

/// A different file has taken our descriptor. Don't leave a reference
/// to it in the child's environment. Keep the stack buffers off the
/// normal exec path.
#[inline(never)]
unsafe fn without_wrapper(
    mut envp: Vector,
    item: &[u8],
    run: impl FnOnce(Vector) -> c_int,
) -> Option<c_int> {
    let mut env = [MaybeUninit::<Str>::uninit(); MAX_PTRS];
    let mut storage = [0; MAX_PRELOAD];
    let mut buf = &mut storage[..];
    let mut dst = env.iter_mut();
    loop {
        let mut p = unsafe { *envp };
        if p.is_null() {
            dst.next()?.write(ptr::null());
            return Some(run(env.as_ptr().cast()));
        }
        envp = unsafe { envp.add(1) };
        let s = unsafe { CStr::from_ptr(p) }.to_bytes();
        if s.starts_with(b"MOLD_WRAPPER_FD=") {
            continue;
        }
        if let Some(value) = s.strip_prefix(PRELOAD) {
            let n = filter_preload(value, item, buf)?;
            p = buf.as_ptr().cast();
            buf = &mut buf[n..];
        }
        dst.next()?.write(p);
    }
}

type Exec = unsafe extern "C" fn(Str, Vector, Vector) -> c_int;
type Execp = unsafe extern "C" fn(Str, Vector) -> c_int;

unsafe fn exec(path: Str, argv: Vector, envp: Vector, search: bool) -> c_int {
    unsafe {
        if is_debug_enabled() {
            let fmt = if search {
                c"mold-wrapper.so: execvpe %s\n"
            } else {
                c"mold-wrapper.so: execve %s\n"
            };
            dprintf(2, fmt.as_ptr(), path);
        }
        let path = redirect(path);
        with_env(envp, |env| {
            if !search || env != environ {
                let name = if search { c"execvpe" } else { c"execve" };
                let f = libc::dlsym(libc::RTLD_NEXT, name.as_ptr());
                if let Some(real) = transmute::<*mut c_void, Option<Exec>>(f) {
                    return real(path, argv, env);
                }
                if !search {
                    return exec_error(libc::ENOSYS);
                }
            }

            let f = libc::dlsym(libc::RTLD_NEXT, c"execvp".as_ptr());
            let Some(real) = transmute::<*mut c_void, Option<Execp>>(f) else {
                return exec_error(libc::ENOSYS);
            };
            if env == environ {
                return real(path, argv);
            }

            // Older systems have execvp but no execvpe.
            let orig = environ;
            environ = env;
            let rc = real(path, argv);
            environ = orig;
            rc
        })
        .unwrap_or_else(|| exec_error(libc::E2BIG))
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execve(path: Str, argv: Vector, envp: Vector) -> c_int {
    unsafe { exec(path, argv, envp, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execvpe(file: Str, argv: Vector, envp: Vector) -> c_int {
    unsafe { exec(file, argv, envp, true) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execv(path: Str, argv: Vector) -> c_int {
    unsafe { exec(path, argv, environ, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execvp(file: Str, argv: Vector) -> c_int {
    unsafe { exec(file, argv, environ, true) }
}

/// The list includes arg0 and the terminating NULL. Only execle takes
/// an explicit environment, immediately after that NULL.
unsafe fn exec_list(
    path: Str,
    arg0: Str,
    mut args: VaList<'_>,
    search: bool,
    has_env: bool,
) -> c_int {
    let mut argv = [MaybeUninit::<Str>::uninit(); MAX_PTRS];
    let mut arg = arg0;
    for slot in &mut argv {
        slot.write(arg);
        if arg.is_null() {
            let envp =
                if has_env { unsafe { args.next_arg::<Vector>() } } else { unsafe { environ } };
            return unsafe { exec(path, argv.as_ptr().cast(), envp, search) };
        }
        arg = unsafe { args.next_arg::<Str>() };
    }
    exec_error(libc::E2BIG)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execl(path: Str, arg0: Str, args: ...) -> c_int {
    unsafe { exec_list(path, arg0, args, false, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execlp(file: Str, arg0: Str, args: ...) -> c_int {
    unsafe { exec_list(file, arg0, args, true, false) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn execle(path: Str, arg0: Str, args: ...) -> c_int {
    unsafe { exec_list(path, arg0, args, false, true) }
}

type Spawn = unsafe extern "C" fn(
    *mut pid_t,
    Str,
    *const posix_spawn_file_actions_t,
    *const posix_spawnattr_t,
    Vector,
    Vector,
) -> c_int;

unsafe fn spawn(
    name: &CStr,
    pid: *mut pid_t,
    path: Str,
    actions: *const posix_spawn_file_actions_t,
    attr: *const posix_spawnattr_t,
    argv: Vector,
    envp: Vector,
) -> c_int {
    unsafe {
        if is_debug_enabled() {
            dprintf(2, c"mold-wrapper.so: %s %s\n".as_ptr(), name.as_ptr(), path);
        }
        let path = redirect(path);
        let f = libc::dlsym(libc::RTLD_NEXT, name.as_ptr());
        let Some(real) = transmute::<*mut c_void, Option<Spawn>>(f) else {
            return libc::ENOSYS;
        };
        // posix_spawn returns the error number directly.
        with_env(envp, |env| real(pid, path, actions, attr, argv, env)).unwrap_or(libc::E2BIG)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn posix_spawn(
    pid: *mut pid_t,
    path: Str,
    actions: *const posix_spawn_file_actions_t,
    attr: *const posix_spawnattr_t,
    argv: Vector,
    envp: Vector,
) -> c_int {
    unsafe { spawn(c"posix_spawn", pid, path, actions, attr, argv, envp) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn posix_spawnp(
    pid: *mut pid_t,
    file: Str,
    actions: *const posix_spawn_file_actions_t,
    attr: *const posix_spawnattr_t,
    argv: Vector,
    envp: Vector,
) -> c_int {
    unsafe { spawn(c"posix_spawnp", pid, file, actions, attr, argv, envp) }
}
