. "$PSScriptRoot/common.ps1"

@'
__declspec(selectany) int value = 42;
int *address(void);
int start(void) { return address() == &value ? value : 0; }
'@ | New-TestObject a.c /Zl /GS-

@'
__declspec(selectany) int value = 13;
int *address(void) { return &value; }
'@ | New-TestObject b.c /Zl /GS-

New-TestExe a.obj b.obj
Test-ExitCode 42
New-TestExe b.obj a.obj
Test-ExitCode 13
