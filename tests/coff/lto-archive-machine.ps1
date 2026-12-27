. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe
Skip-IfToolMissing llvm-ar.exe

# The index includes LLVM modules for several machines. Only a selected
# member can make this link fail a target check.
'int start(void) { return 42; }' | Set-Content -Encoding Ascii main.c
'int other(void) { return 7; }' | Set-Content -Encoding Ascii other.c
$other = if ($machine -eq 'arm64') { 'x86_64' } else { 'aarch64' }
Invoke-TestTool clang.exe --target=$env:TRIPLE -O2 -flto=thin -c main.c -o main.obj
Invoke-TestTool clang.exe "--target=$other-pc-windows-msvc" -O2 -flto=thin -c other.c -o other.obj
Invoke-TestTool llvm-ar.exe rcs mixed.lib other.obj main.obj
New-TestExe mixed.lib
Test-ExitCode 42
Test-LinkError $other /machine:$machine mixed.lib /include:other
