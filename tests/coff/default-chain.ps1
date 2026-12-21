. "$PSScriptRoot/common.ps1"

# A /defaultlib can name an object. Its directives take effect even
# when no archive member is extracted in the same round.
'int dispatch(void); int start(void) { return dispatch(); }' | New-TestObject main.c /Zl /GS-
@'
#pragma comment(linker, "/defaultlib:second.obj")
int first(void) { return 1; }
'@ | New-TestObject first.c /Zl /GS-
@'
#pragma comment(linker, "/defaultlib:first.obj")
#pragma comment(lib, "answer.lib")
int second(void) { return 2; }
'@ | New-TestObject second.c /Zl /GS-
'int dispatch(void) { return 42; }' | New-TestObject answer.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:answer.lib answer.obj

New-TestExe main.obj /defaultlib:first.obj
Test-ExitCode 42
