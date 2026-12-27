. "$PSScriptRoot/common.ps1"

'__declspec(dllexport) int g(void) { return 21; }' | New-TestObject dll.c /Zl /GS-
Invoke-TestTool link.exe /nologo /dll /noentry /out:provider.dll /implib:provider.lib dll.obj

# The import library supplies g and __imp_g. The alias f names the
# thunk for g, so a local __imp_f can point to the same thunk.
'__declspec(dllimport) int f(void); int indirect(void) { return f(); }' |
    New-TestObject indirect.c /MD
@'
#include <windows.h>
int f(void);
int indirect(void);
int main(void) {
#ifdef DELAY
  if (GetModuleHandleA("provider.dll")) return 1;
#endif
  if (indirect() != 21) return 2;
  if (!GetModuleHandleA("provider.dll")) return 3;
  return f() == 21 ? 42 : 4;
}
'@ | Set-Content -Encoding ASCII main.c

Invoke-TestTool cl.exe /nologo /c /MD main.c
Invoke-Mold /out:test.exe main.obj indirect.obj provider.lib kernel32.lib /alternatename:${prefix}f=${prefix}g
Test-ExitCode 42

Invoke-TestTool cl.exe /nologo /c /MD /DDELAY main.c
Invoke-Mold /out:test.exe main.obj indirect.obj provider.lib kernel32.lib /alternatename:${prefix}f=${prefix}g `
    /delayload:provider.dll delayimp.lib /opt:ref
Test-ExitCode 42
