. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# In CodeView, segment zero denotes discarded data. The segment for
# absolute symbols is one past the last PE section, including .reloc.
@'
.globl value
.set value, 42
'@ | Set-Content -Encoding ASCII abs.s
@"
.section .rdata,"dr"
.globl ${prefix}segments
${prefix}segments:
    .secidx value
    .secidx ${prefix}__ImageBase
    $ptr ${prefix}segments

.section .debug`$S,"dr"
.long 4
.long 0xf1
.long .Lend-.Ldata
.Ldata:
.short .Lend-.Lkind
.Lkind:
.short 0x110d
.long 0x74
.secrel32 value
.secidx value
.asciz "value"
.p2align 2
.Lend:
"@ | Set-Content -Encoding ASCII section.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c abs.s -o abs.obj
Invoke-TestTool clang.exe --target=$env:TRIPLE -c section.s -o section.obj

@'
#include <windows.h>
extern const IMAGE_DOS_HEADER __ImageBase;
extern const unsigned short segments[];
int start(void) {
    const char *base = (const char *)&__ImageBase;
    const IMAGE_NT_HEADERS *pe = (const IMAGE_NT_HEADERS *)(base + __ImageBase.e_lfanew);
    unsigned absolute = pe->FileHeader.NumberOfSections + 1;
    return segments[0] == absolute && segments[1] == absolute ? 42 : 1;
}
'@ | New-TestObject main.c /Zl /GS-

$modes = @('/fixed:no')
if ($machine -ne 'arm64') { $modes += '/fixed' }
foreach ($mode in $modes) {
    New-TestExe $mode /debug /pdb:test.pdb abs.obj section.obj main.obj
    Test-ExitCode 42
    if (Get-Command llvm-pdbutil.exe -ErrorAction SilentlyContinue) {
        $globals = Invoke-TestTool llvm-pdbutil.exe dump -globals test.pdb | Out-String
        if ($globals -notmatch 'S_GDATA32[^\r\n]*\bvalue\b') {
            throw 'absolute data symbol missing from PDB'
        }
    }
}
