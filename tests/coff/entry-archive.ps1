. "$PSScriptRoot/common.ps1"

# A library can determine the startup routine even if that routine
# never calls the user's main and the member remains unextracted.
@'
#pragma comment(lib, "must-not-be-opened.lib")
int wmain(void) { return 1; }
'@ | New-TestObject user.c /Zl /GS-
Invoke-Mold /lib /out:user.lib user.obj
@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void mainCRTStartup(void) { ExitProcess(1); }
void wmainCRTStartup(void) { ExitProcess(42); }
'@ | New-TestObject startup.c /Zl /GS-
Invoke-Mold /out:test.exe startup.obj user.lib kernel32.lib
Test-ExitCode 42
