. "$PSScriptRoot/common.ps1"

# Occupy the DLL's preferred base before loading it. The loader must
# apply a DIR64 relocation to p, and the rest of x must be zero-filled.
@'
int x[8192];
int *volatile p = &x[4000];
__declspec(dllexport) int f(void) {
    *p = 42;
    return x[4000] + x[4001];
}
'@ | New-TestObject a.c /Zl /GS-
Invoke-Mold /dll /noentry /dynamicbase /base:0x180000000 /out:a.dll a.obj

@'
#include <windows.h>
int start(void) {
    void *base = (void *)0x180000000;
    VirtualAlloc(base, 65536, MEM_RESERVE, PAGE_NOACCESS);
    HMODULE dll = LoadLibraryA("a.dll");
    if (!dll || dll == base) return 1;
    int (*f)(void) = (int (*)(void))GetProcAddress(dll, "f");
    return f ? f() : 2;
}
'@ | New-TestObject main.c /Zl /GS-
New-TestExe main.obj
Test-ExitCode 42
