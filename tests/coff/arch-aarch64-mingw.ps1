. "$PSScriptRoot/common.ps1"

# The MinGW CRT takes the addresses of both bounds using ADRP even
# when there are no runtime pseudo-relocations.
@'
__declspec(dllimport) void ExitProcess(unsigned);
extern const unsigned __RUNTIME_PSEUDO_RELOC_LIST__[];
extern const unsigned __RUNTIME_PSEUDO_RELOC_LIST_END__[];
void mainCRTStartup(void) {
    const unsigned *p = __RUNTIME_PSEUDO_RELOC_LIST__;
    ExitProcess(p + 3 == __RUNTIME_PSEUDO_RELOC_LIST_END__ &&
                p[0] == 0 && p[1] == 0 && p[2] == 1 ? 42 : 1);
}
'@ | New-TestObject main.c /GS- /Zl

$ld = $env:mold.Replace('mold-link.exe', 'ld.mold.exe')
$dirs = $env:LIB.Split(';') | Where-Object { $_ } | ForEach-Object { "-L$_" }
Invoke-TestTool $ld -m arm64pe -o test.exe main.obj @dirs kernel32.lib
Test-ExitCode 42
