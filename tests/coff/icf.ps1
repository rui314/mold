. "$PSScriptRoot/common.ps1"

@'
int f(void) { return 42; }
int g(void) { return 42; }
int (*volatile a)(void) = f;
int (*volatile b)(void) = g;
int x = 1, y = 2;
int read_x(void) { return x; }
int read_y(void) { return y; }
int start(void) {
    if (read_x() == read_y()) return 2;
    return a == b;
}
'@ | New-TestObject a.c /Gy /GS- /Zl

New-TestExe a.obj '/opt:ref,noicf'
Test-ExitCode 0
New-TestExe a.obj '/opt:ref,icf'
Test-ExitCode 1
