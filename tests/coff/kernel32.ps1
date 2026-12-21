. "$PSScriptRoot/common.ps1"

@'
#include <windows.h>
#pragma comment(lib, "kernel32.lib")
void start(void) { ExitProcess(42); }
'@ | New-TestObject main.c /Zl /GS-

Invoke-Mold /out:test.exe /entry:start /subsystem:console main.obj
Test-ExitCode 42
