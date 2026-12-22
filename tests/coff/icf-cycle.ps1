. "$PSScriptRoot/common.ps1"

# Each object contains a cycle of calls. Only the last function has
# a different constant in c.obj. The distinction must reach the head.
@'
int HEAD(int);
static int f0(int n) { return n ? HEAD(n - 1) : VALUE; }
#define STEP(i, j) static int f##i(int n) { return f##j(n); }
STEP(1, 0) STEP(2, 1) STEP(3, 2) STEP(4, 3)
STEP(5, 4) STEP(6, 5) STEP(7, 6) STEP(8, 7)
int HEAD(int n) { return f8(n); }
'@ | Set-Content -Encoding ASCII cycle.c
$flags = '/nologo', '/c', '/Od', '/Gy', '/Zl', '/GS-'
Invoke-TestTool cl.exe @flags /DHEAD=a /DVALUE=17 /Foa.obj cycle.c
Invoke-TestTool cl.exe @flags /DHEAD=b /DVALUE=17 /Fob.obj cycle.c
Invoke-TestTool cl.exe @flags /DHEAD=c /DVALUE=25 /Foc.obj cycle.c

@'
int a(int), b(int), c(int);
int (*volatile p)(int) = a;
int (*volatile q)(int) = b;
int (*volatile r)(int) = c;
int start(void) {
    if (p == r || p(1) != 17 || q(1) != 17 || r(1) != 25) return 2;
    return p == q;
}
'@ | New-TestObject main.c /Zl /GS-

New-TestExe main.obj a.obj b.obj c.obj '/opt:ref,noicf'
Test-ExitCode 0
New-TestExe main.obj a.obj b.obj c.obj '/opt:ref,icf'
Test-ExitCode 1
