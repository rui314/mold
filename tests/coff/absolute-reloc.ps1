. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Define the absolute symbol in a separate object. Its value is
# independent of the image base.
@"
.globl ${prefix}absolute
.set ${prefix}absolute, 0x12345678
"@ | Set-Content -Encoding ASCII abs.s
@"
.data
.globl ${prefix}relative
${prefix}relative:
    .rva ${prefix}absolute
"@ | Set-Content -Encoding ASCII relative.s
@'
extern char absolute, __ImageBase;
extern unsigned relative;
int start(void) {
    unsigned rva = (unsigned)((unsigned __int64)&absolute - (unsigned __int64)&__ImageBase);
    return rva == 0x02345678 && relative == rva ? 42 : 0;
}
'@ | New-TestObject main.c /Zl /GS-

Invoke-TestTool clang.exe --target=$env:TRIPLE -c abs.s -o abs.obj
Invoke-TestTool clang.exe --target=$env:TRIPLE -c relative.s -o relative.obj
if ($machine -eq 'arm64') {
    Test-LinkError '/fixed' /fixed main.obj
    Test-LinkError '/dynamicbase:no' /dynamicbase:no main.obj
    Test-LinkError '/base' /base:0x10000000 main.obj
    New-TestExe /base:0x110000000 main.obj relative.obj abs.obj
} else {
    New-TestExe /fixed /dynamicbase:no /base:0x10000000 main.obj relative.obj abs.obj
}
Test-ExitCode 42
