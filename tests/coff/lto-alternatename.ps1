. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The reference in the IR names hook, not the fallback selected by the linker.
@"
#pragma comment(linker, "/alternatename:${prefix}hook=${prefix}fallback")
int hook(void);
int start(void) { return hook(); }
"@ | Set-Content -Encoding Ascii main.c
'int fallback(void) { return 42; }' | Set-Content -Encoding Ascii fallback.c
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:-flto=$mode" main.c fallback.c
    Invoke-Mold /lib /out:hooks.lib fallback.obj
    New-TestExe main.obj hooks.lib
    Test-ExitCode 42
}
