. "$PSScriptRoot/common.ps1"

@'
STRINGTABLE
BEGIN
    1 "Hello"
    42 "World"
END
'@ | Set-Content -Encoding ASCII a.rc
Invoke-TestTool rc.exe /fo a.res a.rc
Invoke-TestTool cvtres.exe /nologo /machine:$machine /out:a.obj a.res

@'
#include <windows.h>
int start(void) {
    HMODULE exe = GetModuleHandleA(NULL);
    char buf[16];
    if (LoadStringA(exe, 1, buf, sizeof(buf)) != 5 || buf[0] != 'H') return 1;
    if (LoadStringA(exe, 42, buf, sizeof(buf)) != 5 || buf[0] != 'W') return 2;
    return 42;
}
'@ | New-TestObject main.c /Zl /GS-

New-TestExe main.obj a.obj user32.lib
Test-ExitCode 42
