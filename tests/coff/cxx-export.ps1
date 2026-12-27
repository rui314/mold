. "$PSScriptRoot/common.ps1"

# The DLL exports a plain name, but the import library must provide
# the C++ symbol for the alias, including its argument types.
'int answer(int x) { return x + 2; }' | New-TestObject api.cpp /Zl /GS-
@'
EXPORTS
  renamed=answer
'@ | Set-Content -Encoding ASCII api.def
Invoke-Mold /dll /noentry /out:api.dll /def:api.def api.obj

@'
extern "C" __declspec(dllimport) void *__stdcall GetModuleHandleA(const char *);
extern "C" __declspec(dllimport) void *__stdcall GetProcAddress(void *, const char *);
__declspec(dllimport) int renamed(int);
extern "C" int start() {
    void *module = GetModuleHandleA("api.dll");
    return GetProcAddress(module, "renamed") ? renamed(40) : 0;
}
'@ | New-TestObject main.cpp /Zl /GS-
New-TestExe main.obj api.lib
Test-ExitCode 42
