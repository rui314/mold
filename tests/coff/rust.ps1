. "$PSScriptRoot/common.ps1"

# Exercise the Windows unwind tables and ask Rust to find the source
# location in the PDB after the panicking thread has exited.
@'
use std::backtrace::Backtrace;
use std::panic;

#[inline(never)]
fn worker() {
    panic::panic_any(Backtrace::force_capture());
}

fn main() {
    panic::set_hook(Box::new(|_| {}));
    let error = std::thread::spawn(worker).join().unwrap_err();
    let trace = error.downcast::<Backtrace>().unwrap();
    println!("{trace}");
}
'@ | Set-Content -Encoding ASCII main.rs

Invoke-TestTool rustc --target $env:TRIPLE -C linker-flavor=msvc -C "linker=$env:mold" -C debuginfo=2 -O main.rs -o test.exe
$trace = Invoke-TestTool .\test.exe | Out-String
Write-Output $trace
if ($trace -notmatch '::worker' -or $trace -notmatch 'main\.rs:\d+') {
    throw 'missing Rust stack frame or source line'
}
