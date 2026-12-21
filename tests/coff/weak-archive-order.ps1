. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# The first library satisfying a reference wins. Strength only breaks
# ties between definitions already selected for the link.
'int pick(void); int start(void) { return pick(); }' | New-TestObject main.c /Zl /GS-
'int pick(void) { return 22; }' | New-TestObject strong.c /Zl /GS-
Invoke-Mold /lib /out:strong.lib strong.obj
'__attribute__((weak)) int pick(void) { return 11; }' | Set-Content -Encoding Ascii weak.c
foreach ($mode in '-fno-lto', '-flto=full', '-flto=thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:$mode" weak.c
    Invoke-Mold /lib /out:weak.lib weak.obj
    New-TestExe main.obj weak.lib strong.lib
    Test-ExitCode 11
    New-TestExe main.obj strong.lib weak.lib
    Test-ExitCode 22
    New-TestExe main.obj weak.obj strong.lib
    Test-ExitCode 11
    New-TestExe main.obj weak.obj strong.obj
    Test-ExitCode 22
}
