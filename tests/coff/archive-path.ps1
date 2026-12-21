. "$PSScriptRoot/common.ps1"

# Two libraries have the same basename. A /wholearchive option found
# via /libpath must leave the unrelated second library alone.
New-Item -ItemType Directory one, two | Out-Null
'int f(void) { return 42; }' | New-TestObject first.c /Zl /GS-
@'
#pragma comment(lib, "must-not-be-loaded.lib")
int unused(void) { return 1; }
'@ | New-TestObject second.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:one\foo.lib first.obj
Invoke-TestTool lib.exe /nologo /out:two\foo.lib second.obj
'int f(void); int start(void) { return f(); }' | New-TestObject main.c /Zl /GS-

New-TestExe main.obj /libpath:one /wholearchive:foo.lib two\foo.lib
Test-ExitCode 42

# A qualified /nodefaultlib refers to the name as requested.
New-TestExe main.obj /defaultlib:one\foo.lib /nodefaultlib:two\foo.lib
Test-ExitCode 42
