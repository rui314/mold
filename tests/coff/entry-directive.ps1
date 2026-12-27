. "$PSScriptRoot/common.ps1"

@'
#pragma comment(linker, "/entry:first")
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void first(void) { ExitProcess(1); }
void third(void) { ExitProcess(3); }
'@ | New-TestObject a.c /Zl /GS-
@'
#pragma comment(linker, "/entry:second")
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void second(void) { ExitProcess(2); }
'@ | New-TestObject b.c /Zl /GS-

# link.exe keeps the first entry point unless the command line set one.
Invoke-Mold /subsystem:console /out:test.exe a.obj b.obj kernel32.lib
Test-ExitCode 1
Invoke-Mold /subsystem:console /out:test.exe b.obj a.obj kernel32.lib
Test-ExitCode 2
Invoke-Mold /subsystem:console /entry:third /out:test.exe a.obj b.obj kernel32.lib
Test-ExitCode 3
