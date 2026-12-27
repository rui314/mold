. "$PSScriptRoot/common.ps1"

# Wait for the default library providing WinMain before selecting the
# console startup routine. Its member's directives must never apply.
@'
#pragma comment(lib, "must-not-open.lib")
void mainCRTStartup(void) {}
'@ | New-TestObject console.c /Zl /GS-
@'
#pragma comment(lib, "gui.lib")
int trigger(void) { return 1; }
'@ | New-TestObject trigger.c /Zl /GS-
@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
int WinMain(void) { return 1; }
void WinMainCRTStartup(void) { ExitProcess(42); }
'@ | New-TestObject gui.c /Zl /GS-

foreach ($name in 'console', 'trigger', 'gui') {
    Invoke-Mold /lib "/out:$name.lib" "$name.obj"
}
Invoke-Mold /machine:$machine /include:${prefix}trigger /out:test.exe console.lib trigger.lib kernel32.lib
Test-ExitCode 42
