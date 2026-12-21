. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Both translation units emit the same template and selectany data.
# The out-of-line template calls a real DLL import.
'__declspec(dllexport) int step(int n) { return n + 1; }' | New-TestObject step.c /Zl /GS-
Invoke-Mold /dll /noentry /out:provider.dll step.obj
@'
extern "C" __declspec(dllimport) int step(int);
__declspec(selectany) int bias = 1;
template<class T> __declspec(noinline) int invoke(T n) { return step(n) + bias; }
int other();
'@ | Set-Content -Encoding Ascii shared.h
@'
#include "shared.h"
extern "C" int start() { return invoke<int>(18) + other(); }
'@ | Set-Content -Encoding Ascii main.cpp
@'
#include "shared.h"
int other() { return invoke<int>(20); }
'@ | Set-Content -Encoding Ascii other.cpp

$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c')
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" main.cpp
    foreach ($second in '-fno-lto', '-flto=full', '-flto=thin') {
        Invoke-TestTool clang.exe @flags "/clang:$second" other.cpp
        Invoke-Mold /lib /out:other.lib other.obj
        New-TestExe main.obj other.lib provider.lib
        Test-ExitCode 42
    }
}
