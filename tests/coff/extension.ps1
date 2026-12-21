. "$PSScriptRoot/common.ps1"

# One argument denotes an object, the other a library.
'int f(void); int start(void) { return f(); }' | New-TestObject foo.c /Zl /GS-
'int f(void) { return 42; }' | New-TestObject f.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:foo.lib f.obj
New-TestExe foo /wholearchive:foo
Test-ExitCode 42
