. "$PSScriptRoot/common.ps1"

# The CRT relies on suffix sorting for its initializer lists. Emit the
# records out of order and read them in the order seen by the loader.
@'
#pragma section(".list$Z", read)
#pragma section(".list$A", read)
#pragma section(".list$M", read)
__declspec(allocate(".list$Z")) int z = 3;
__declspec(allocate(".list$A")) int a = 1;
__declspec(allocate(".list$M")) int m = 2;
int start(void) {
    volatile int *p = &a;
    return p[0] * 100 + p[1] * 10 + p[2];
}
'@ | New-TestObject a.c /Zl /GS-

New-TestExe a.obj
Test-ExitCode 123
