. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# The IR calls f. Only the generated code refers to the actual object __imp_f.
@'
__declspec(dllimport) int f(void);
int start(void) { return f(); }
'@ | Set-Content -Encoding Ascii main.c
@'
static int impl(void) { return 42; }
int (*__imp_f)(void) = impl;
'@ | Set-Content -Encoding Ascii ptr.c
'int f(void) { return 43; }' | Set-Content -Encoding Ascii local.c
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:-flto=$mode" main.c ptr.c local.c
    Invoke-Mold /lib /out:ptr.lib ptr.obj
    New-TestExe main.obj ptr.lib
    Test-ExitCode 42
    # If no object defines __imp_f, the linker supplies a pointer to the local f.
    New-TestExe main.obj local.obj
    Test-ExitCode 43
}
