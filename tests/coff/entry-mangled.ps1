. "$PSScriptRoot/common.ps1"

# The linker accepts an undecorated C++ entry point. An exact match
# takes precedence when both spellings are present.
@'
extern "C" __declspec(dllimport) void __stdcall ExitProcess(unsigned);
void begin() { ExitProcess(42); }
'@ | New-TestObject main.cpp /Zl /GS-
Invoke-Mold /entry:begin /subsystem:console /out:test.exe main.obj kernel32.lib
Test-ExitCode 42

@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void begin(void) { ExitProcess(7); }
'@ | New-TestObject exact.c /Zl /GS-
Invoke-Mold /entry:begin /subsystem:console /out:test.exe main.obj exact.obj kernel32.lib
Test-ExitCode 7
