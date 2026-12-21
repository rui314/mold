. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# A native reference selects api. Its directives extract anchor, whose
# default library finally resolves both a call and an exported symbol.
'int api(void); int start(void) { return api(); }' | New-TestObject main.c /Zl /GS-
@'
#pragma comment(lib, "bridge.lib")
#pragma comment(linker, "/include:anchor")
#pragma comment(linker, "/export:public_alias=implementation,@17")
int helper(void);
int api(void) { return helper(); }
'@ | Set-Content -Encoding Ascii api.c
@'
#pragma comment(lib, "provider.lib")
int anchor(void) { return 7; }
'@ | Set-Content -Encoding Ascii anchor.c
@'
#pragma comment(lib, "must-not-be-opened.lib")
int unused(void) { return 9; }
'@ | Set-Content -Encoding Ascii unused.c
'int helper(void) { return 42; }' | Set-Content -Encoding Ascii helper.c
'int implementation(void) { return 15; }' | Set-Content -Encoding Ascii impl.c

foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:-flto=$mode" api.c anchor.c unused.c helper.c impl.c
    Invoke-Mold /lib /out:api.lib api.obj unused.obj
    Invoke-Mold /lib /out:bridge.lib anchor.obj
    Invoke-Mold /lib /out:provider.lib helper.obj impl.obj
    New-TestExe /opt:ref main.obj api.lib
    Test-ExitCode 42
    if (!(Test-FileContains test.exe public_alias)) { throw 'missing export from bitcode' }
}
