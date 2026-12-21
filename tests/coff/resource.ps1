. "$PSScriptRoot/common.ps1"

'42 RCDATA { "mold-test-resource" }' | Set-Content -Encoding ASCII a.rc
Invoke-TestTool rc.exe /fo a.res a.rc

@'
#include <windows.h>
int start(void) {
    HRSRC info = FindResourceA(NULL, MAKEINTRESOURCEA(42), RT_RCDATA);
    if (!info || SizeofResource(NULL, info) != 18) return 1;
    HGLOBAL res = LoadResource(NULL, info);
    const char *data = (const char *)LockResource(res);
    if (!data) return 2;
    for (int i = 0; i < 18; ++i)
        if (data[i] != "mold-test-resource"[i]) return 3;
    return 42;
}
'@ | New-TestObject a.c /Zl /GS-

New-TestExe a.obj a.res
Test-ExitCode 42
