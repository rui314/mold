. "$PSScriptRoot/common.ps1"

@"
#pragma comment(linker, "/alternatename:${prefix}f=${prefix}other")
int f(void);
int other(void) { return 42; }
int start(void) { return f(); }
"@ | New-TestObject a.c /Zl /GS-

New-TestExe a.obj
Test-ExitCode 42
'int f(void) { return 3; }' | New-TestObject b.c /Zl /GS-
New-TestExe a.obj b.obj
Test-ExitCode 3
