. "$PSScriptRoot/common.ps1"

# There is no definition of late_target when its import pointer is
# first seen. The next round adds a local definition via /defaultlib.
'__declspec(dllimport) int late_target(void); int start(void) { return late_target(); }' |
    New-TestObject main.c /Zl /GS-
@'
#pragma comment(lib, "value.lib")
int activate(void) { return 1; }
'@ | New-TestObject trigger.c /Zl /GS-
'int late_target(void) { return 42; }' | New-TestObject value.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:trigger.lib trigger.obj
Invoke-TestTool lib.exe /nologo /out:value.lib value.obj
New-TestExe main.obj trigger.lib /include:${prefix}activate
Test-ExitCode 42

# An import pointer can also be introduced solely by a directive.
@"
#pragma comment(linker, "/alternatename:${prefix}slot=__imp_${prefix}late_target")
extern int (*slot)(void);
int start(void) { return slot(); }
"@ | New-TestObject alias.c /Zl /GS-
New-TestExe alias.obj value.lib
Test-ExitCode 42
