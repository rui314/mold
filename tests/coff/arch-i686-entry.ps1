. "$PSScriptRoot/common.ps1"

# Unlike /export, /entry takes the C spelling even with the argument
# size suffix. Both spellings below refer to _begin@0.
@'
#include <windows.h>
void __stdcall begin(void) { ExitProcess(42); }
'@ | New-TestObject main.c /Zl /GS-
foreach ($entry in 'begin', 'begin@0') {
    Invoke-Mold /entry:$entry /subsystem:console /out:test.exe main.obj kernel32.lib
    Test-ExitCode 42
}

# WinMain is _WinMain@16. Infer the GUI subsystem and use the CRT
# startup routine even without /entry or /subsystem.
@'
#include <windows.h>
int WINAPI WinMain(HINSTANCE a, HINSTANCE b, LPSTR c, int d) { return 42; }
'@ | New-TestObject gui.c /MD
Invoke-Mold /out:test.exe gui.obj
Test-ExitCode 42
