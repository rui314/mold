. "$PSScriptRoot/common.ps1"

@'
#pragma comment(lib, "first.lib")
int f(void);
int start(void) { return f(); }
'@ | New-TestObject main.c /Zl /GS-

@'
#pragma comment(lib, "second.lib")
int g(void);
int f(void) { return g() + 2; }
'@ | New-TestObject long-member-name.c /Zl /GS-

'int g(void) { return 40; }' | New-TestObject g.c /Zl /GS-

# An unused member must not make the link depend on a missing file.
@'
#pragma comment(lib, "nonexistent.lib")
int dead(void) { return 0; }
'@ | New-TestObject dead.c /Zl /GS-

New-Item -ItemType Directory libraries | Out-Null
Invoke-TestTool lib.exe /nologo /out:libraries\first.lib dead.obj long-member-name.obj
Invoke-TestTool lib.exe /nologo /out:libraries\second.lib g.obj
New-TestExe main.obj /libpath:libraries
Test-ExitCode 42
