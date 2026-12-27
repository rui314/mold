. "$PSScriptRoot/common.ps1"

# Match undecorated exports to COFF symbols with different calling
# conventions. The import library has to decorate aliases as well.
@'
__declspec(dllexport) int plain(void) { return 6; }
int __stdcall s(int n) { return n + 1; }
int __fastcall f(int n) { return n + 2; }
int __vectorcall v(int n) { return n + 3; }
'@ | New-TestObject api.c /Zl /GS-
@'
EXPORTS
    renamed=s
    f
    v
'@ | Set-Content -Encoding ASCII api.def

@'
#include <windows.h>
int plain(void);
__declspec(dllimport) int __stdcall renamed(int);
int __fastcall f(int);
__declspec(dllimport) int __vectorcall v(int);
int main(void) {
    HMODULE m = GetModuleHandleA("api.dll");
    if (!GetProcAddress(m, "plain") || !GetProcAddress(m, "renamed") ||
        !GetProcAddress(m, "f") || !GetProcAddress(m, "v")) return 1;
    return plain() + renamed(10) + f(10) + v(10);
}
'@ | New-TestObject main.c /MD

# Check both directions of import library compatibility with link.exe.
New-Item -ItemType Directory one, two | Out-Null
Invoke-Mold /dll /noentry /out:one/api.dll /def:api.def api.obj
Invoke-TestTool link.exe /nologo /out:one/test.exe main.obj one/api.lib kernel32.lib
Test-ExitCode 42 .\one\test.exe

Invoke-TestTool link.exe /nologo /dll /noentry /out:two/api.dll /def:api.def api.obj
Invoke-Mold /out:two/test.exe main.obj two/api.lib kernel32.lib
Test-ExitCode 42 .\two\test.exe
