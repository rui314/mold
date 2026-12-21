. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue) -or
    !(Get-Command llvm-ar.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe or llvm-ar.exe unavailable, skipped'
    exit 0
}

# The index includes LLVM modules for several machines. Only a selected
# member can make this link fail a target check.
'int start(void) { return 42; }' | Set-Content -Encoding Ascii main.c
'int other(void) { return 7; }' | Set-Content -Encoding Ascii other.c
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -O2 -flto=thin -c main.c -o main.obj
Invoke-TestTool clang.exe --target=aarch64-pc-windows-msvc -O2 -flto=thin -c other.c -o other.obj
Invoke-TestTool llvm-ar.exe rcs mixed.lib other.obj main.obj
New-TestExe mixed.lib
Test-ExitCode 42
Test-LinkError 'aarch64' mixed.lib /include:other
