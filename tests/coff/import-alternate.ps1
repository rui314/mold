. "$PSScriptRoot/common.ps1"

'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject call.c /Zl /GS- /Gy
'int f(void) { return 9; }' | New-TestObject f.c /Zl /GS- /Gy
'int g(void) { return 8; }' | New-TestObject g.c /Zl /GS- /Gy
"int g(void); int (*${imp}g)(void) = g;" | New-TestObject pointer.c /Zl /GS-

# A real __imp_g takes precedence over a local pointer to f. Merely
# defining g does not give __imp_g the same priority.
$alias = "/alternatename:__imp_${prefix}f=__imp_${prefix}g"
foreach ($opt in '/opt:ref', '/opt:noref') {
    New-TestExe call.obj f.obj $alias $opt
    Test-ExitCode 9
    New-TestExe call.obj f.obj g.obj $alias $opt
    Test-ExitCode 9
    New-TestExe call.obj f.obj g.obj pointer.obj $alias $opt
    Test-ExitCode 8

    New-TestExe call.obj f.obj g.obj pointer.obj $opt `
        /alternatename:${prefix}slot=__imp_${prefix}g /alternatename:__imp_${prefix}f=${prefix}slot
    Test-ExitCode 8
}

Test-LinkError 'cyclic alias' call.obj f.obj $alias /alternatename:__imp_${prefix}g=__imp_${prefix}f

# The local slot for f hides the alias until a selected archive
# member makes the real __imp_g definition available.
@'
#pragma comment(lib, "pointer.lib")
int trigger(void) { return 0; }
'@ | New-TestObject trigger.c /Zl /GS-
Invoke-Mold /lib /out:trigger.lib trigger.obj
Invoke-Mold /lib /out:pointer.lib pointer.obj
New-TestExe call.obj f.obj g.obj trigger.lib /include:${prefix}trigger $alias
Test-ExitCode 8
