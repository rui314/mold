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

# A MinGW DLL exports add@4, while both the import library and a
# direct reference to the DLL must resolve the COFF symbol _add@4.
@'
int __stdcall DllMainCRTStartup(void *m, unsigned reason, void *p) { return 1; }
int value = 40;
int __stdcall add(int n) { return value + n; }
'@ | New-TestObject api.c /GS- /Zl
Invoke-TestTool $ld -mi386pe -shared api.obj -o api.dll --out-implib=api.a --output-def=api.def
if (!((Get-Content api.def) -cmatch '^    add@4 @\d+$')) { throw 'bad stdcall export' }

@'
__declspec(dllimport) extern int value;
__declspec(dllimport) int __stdcall add(int);
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void mainCRTStartup(void) { ExitProcess(value == 40 ? add(2) : 1); }
'@ | New-TestObject client.c /GS- /Zl
foreach ($lib in 'api.a', 'api.dll') {
    Invoke-TestTool $ld -mi386pe -o test.exe client.obj $lib @dirs kernel32.lib
    Test-ExitCode 42
}
