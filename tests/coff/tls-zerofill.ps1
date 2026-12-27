. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The uninitialized field must be part of the TLS template. It cannot
# follow _tls_end even when ordinary BSS lives in the same output section.
@"
#ifdef __i386__
// MSVC normally gets the TEB offset of the TLS array from the CRT.
.globl __tls_array
.set __tls_array, 0x2c
#endif
.section .tls,"dw"
_tls_start: .byte 0
.section .tls`$B,"bw"
.globl ${prefix}tlsb
.p2align 4
${prefix}tlsb: .space 4
.section .tls`$C,"dw"
.globl ${prefix}tlsc
${prefix}tlsc: .long 40
.section .tls`$ZZZ,"dw"
_tls_end: .byte 0
.data
.globl ${prefix}_tls_index
${prefix}_tls_index: .long 0
.section .rdata,"dr"
.globl ${prefix}_tls_used
${prefix}_tls_used:
    $ptr _tls_start, _tls_end, ${prefix}_tls_index, 0
    .long 0, 0
.globl ${prefix}offsets
${prefix}offsets:
    .secrel32 ${prefix}tlsb
    .secrel32 ${prefix}tlsc
    .secrel32 _tls_end
"@ | Set-Content -Encoding ASCII tls.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c tls.S -o tls.obj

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
