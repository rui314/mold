. "$PSScriptRoot/common.ps1"

# __imp_f initially points to the local definition of f. Extracting
# trigger adds an alias and an export, each requiring another member.
'int f(void) { return 9; }' | New-TestObject local.c /Zl /GS-
'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject main.c /Zl /GS-
@"
#pragma comment(linker, "/alternatename:__imp_${prefix}f=${prefix}slot")
#pragma comment(linker, "/export:late_export=${prefix}impl")
int trigger(void) { return 1; }
"@ | New-TestObject trigger.c /Zl /GS-
'static int alt(void) { return 17; } int (*slot)(void) = alt;' |
    New-TestObject slot.c /Zl /GS-
'int impl(void) { return 3; }' | New-TestObject impl.c /Zl /GS-
Invoke-Mold /lib /out:extra.lib trigger.obj slot.obj impl.obj

New-TestExe main.obj local.obj extra.lib /include:${prefix}trigger /opt:ref
Test-ExitCode 17
if (!(Test-FileContains test.exe late_export)) { throw 'missing export from archive' }
