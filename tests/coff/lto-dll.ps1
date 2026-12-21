. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Only the export directive in the LLVM module keeps answer alive.
'__declspec(dllexport) int answer(void) { return 42; }' |
    Set-Content -Encoding ASCII dll.c
@'
__declspec(dllimport) int answer(void);
int start(void) { return answer(); }
'@ | New-TestObject main.c /Zl /GS-

foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /c /GS- /Zl /O2 "/clang:-flto=$mode" dll.c
    Invoke-Mold /out:answer.dll /dll /noentry /opt:ref dll.obj
    New-TestExe main.obj answer.lib
    Test-ExitCode 42
    Remove-Item answer.dll, answer.lib
}
