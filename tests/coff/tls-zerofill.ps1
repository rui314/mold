. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The uninitialized field must be part of the TLS template. It cannot
# follow _tls_end even when ordinary BSS lives in the same output section.
@'
.section .tls,"dw"
_tls_start: .byte 0
.section .tls$B,"bw"
.globl tlsb
.p2align 4
tlsb: .space 4
.section .tls$C,"dw"
.globl tlsc
tlsc: .long 40
.section .tls$ZZZ,"dw"
_tls_end: .byte 0
.data
.globl _tls_index
_tls_index: .long 0
.section .rdata,"dr"
.globl _tls_used
_tls_used:
    .quad _tls_start, _tls_end, _tls_index, 0
    .long 0, 0
.globl offsets
offsets:
    .secrel32 tlsb
    .secrel32 tlsc
    .secrel32 _tls_end
'@ | Set-Content -Encoding ASCII tls.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c tls.s -o tls.obj

@'
extern __declspec(thread) volatile int tlsb, tlsc;
extern const unsigned offsets[];
int start(void) {
    if (offsets[0] != 16 || offsets[1] != 20 || offsets[2] != 24) return 1;
    if (tlsb || tlsc != 40) return 2;
    tlsb = 2;
    return tlsb + tlsc;
}
'@ | New-TestObject main.c /Zl /GS- /Zc:tlsGuards-

New-TestExe tls.obj main.obj
Test-ExitCode 42
New-TestExe /merge:.tls=.data tls.obj main.obj
Test-ExitCode 42
