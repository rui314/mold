. "$PSScriptRoot/common.ps1"

# The CRT refers to the constructor and destructor lists by their
# C names. An explicit -e takes the actual COFF symbol.
@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
extern const int __CTOR_LIST__[], __DTOR_LIST__[];
void mainCRTStartup(void) {
    ExitProcess(__CTOR_LIST__[0] == -1 && __DTOR_LIST__[0] == -1 ? 42 : 1);
}
void start(void) { ExitProcess(43); }
'@ | New-TestObject main.c /GS- /Zl

$ld = $env:mold.Replace('mold-link.exe', 'ld.mold.exe')
$dirs = $env:LIB.Split(';') | Where-Object { $_ } | ForEach-Object { "-L$_" }
Invoke-TestTool $ld -m i386pe -o test.exe main.obj @dirs kernel32.lib
Test-ExitCode 42
Invoke-TestTool $ld -mi386pe -e _start -o test.exe main.obj @dirs kernel32.lib
Test-ExitCode 43
