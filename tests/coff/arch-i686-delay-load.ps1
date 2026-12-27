. "$PSScriptRoot/common.ps1"

# A first __vectorcall passes arguments in ECX, EDX, XMM0 through
# XMM5 and on the stack. None may be clobbered by the delay helper.
@'
__declspec(dllexport) double __vectorcall sum(int a, int b, double c, double d,
    double e, double f, double g, double h, int i) {
    return a + b + c + d + e + f + g + h + i;
}
'@ | New-TestObject sum.c /MD
Invoke-Mold /dll /out:sum.dll sum.obj

@'
double __vectorcall sum(int, int, double, double, double, double, double, double, int);
__declspec(dllexport) int run(void) {
    return (int)sum(1, 2, 3, 4, 5, 6, 7, 8, 6);
}
'@ | New-TestObject run.c /MD
Invoke-Mold /dll /out:run.dll /base:0x10000000 run.obj sum.lib delayimp.lib /delayload:sum.dll

# The jump through the IAT and both push instructions in the resolver
# use absolute addresses. Force all three to be rebased.
@'
#include <windows.h>
int start(void) {
    void *base = (void *)0x10000000;
    VirtualAlloc(base, 65536, MEM_RESERVE, PAGE_NOACCESS);
    HMODULE dll = LoadLibraryA("run.dll");
    if (!dll || dll == base || GetModuleHandleA("sum.dll")) return 1;
    int (*run)(void) = (int (*)(void))GetProcAddress(dll, "run");
    return run ? run() : 2;
}
'@ | New-TestObject main.c /Zl /GS-
New-TestExe main.obj
Test-ExitCode 42
