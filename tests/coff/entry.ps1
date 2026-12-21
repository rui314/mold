. "$PSScriptRoot/common.ps1"

'int f(void); int start(void) { return f() + 2; }' | New-TestObject a.c /Zl /GS-
'int f(void) { return 40; }' | New-TestObject b.c /Zl /GS-
New-TestExe a.obj b.obj
Test-ExitCode 42
