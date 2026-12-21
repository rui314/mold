. "$PSScriptRoot/common.ps1"

# A standard import library contains short imports as well as ordinary
# COFF members for the DLL descriptor and table terminators.
'__declspec(dllexport) int f(void) { return 7; }' | New-TestObject dll.c /Zl /GS-
Invoke-TestTool link.exe /nologo /dll /noentry /out:other.dll /implib:other.lib dll.obj
'int f(void) { return 31; }' | New-TestObject local.c /MD
'int n = 0; int f(void); int main(void) { return n + f(); }' | New-TestObject main.c /MD

Invoke-Mold /out:test.exe main.obj /wholearchive:other.lib
Test-ExitCode 7

# Only /wholearchive can pull in this otherwise unreferenced initializer.
@'
extern "C" int n;
struct Init { Init() { n = 10; } };
Init init;
'@ | New-TestObject init.cpp /MD
Invoke-TestTool lib.exe /nologo /out:mixed.lib other.lib init.obj

# The ordinary object is always extracted, but the import is still lazy.
Invoke-Mold /out:test.exe /wholearchive:mixed.lib main.obj local.obj /opt:noref
Test-ExitCode 41
if (Test-FileContains test.exe 'other.dll') { throw 'unexpected dependency on other.dll' }
Invoke-Mold /out:test.exe main.obj /wholearchive:mixed.lib
Test-ExitCode 17
