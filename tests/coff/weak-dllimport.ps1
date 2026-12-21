. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Clang's weak f is an alias to a COMDAT named .weak.f.default.
# The only reference to it is through a locally resolved import slot.
'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject main.c /Zl /GS-
'__attribute__((weak)) int f(void) { return 42; }' | Set-Content -Encoding ASCII weak.c
foreach ($mode in '-fno-lto', '-flto=full', '-flto=thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /Gy /Z7 /c "/clang:$mode" weak.c
    Invoke-Mold /lib /out:weak.lib weak.obj
    foreach ($opt in '/opt:ref,icf', '/opt:noref,noicf') {
        New-TestExe main.obj weak.lib $opt /debug:none
        Test-ExitCode 42
    }
}
