// The Windows ZIP contains the linker as mold-link.exe and this launcher
// as mold.exe, ld.mold.exe and mold-lib.exe.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr::null;

use windows_sys::Win32::Foundation::{TRUE, WAIT_OBJECT_0};
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::Threading::*;

fn main() {
    match run() {
        Ok(status) => std::process::exit(status),
        Err(err) => {
            eprintln!("mold: cannot run mold-link.exe: {err}");
            std::process::exit(1);
        }
    }
}

fn run() -> io::Result<i32> {
    let exe = std::env::current_exe()?;
    if exe.file_name().is_some_and(|s| s.eq_ignore_ascii_case("mold-link.exe")) {
        return Err(io::Error::other("mold-link.exe is a copy of the launcher"));
    }
    let path = exe.with_file_name("mold-link.exe");
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();

    // mold selects its driver by argv[0]. Pass the original command line
    // verbatim, including the program name. CreateProcessW needs a writable copy.
    // SAFETY: GetCommandLineW returns a NUL-terminated string that lives for
    // the duration of the process. Both buffers are valid through CreateProcessW.
    unsafe {
        let cmd = GetCommandLineW();
        let mut cmd = std::slice::from_raw_parts(cmd, lstrlenW(cmd) as usize + 1).to_vec();
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: GetStdHandle(STD_INPUT_HANDLE),
            hStdOutput: GetStdHandle(STD_OUTPUT_HANDLE),
            hStdError: GetStdHandle(STD_ERROR_HANDLE),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let mut status = 0;
        if CreateProcessW(
            path.as_ptr(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            TRUE,
            0,
            null(),
            null(),
            &si,
            &mut pi,
        ) == 0
            || WaitForSingleObject(pi.hProcess, INFINITE) != WAIT_OBJECT_0
            || GetExitCodeProcess(pi.hProcess, &mut status) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(status as i32)
    }
}
