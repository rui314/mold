. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Leave one instruction before the less aligned function. Folding must
# preserve the stronger alignment even if the first copy survives.
@"
.macro return42
#ifdef __aarch64__
    mov w0, #42
#else
    movl `$42, %eax
#endif
    ret
.endm
.section .text`$A,"xr",discard,pad
.globl pad
.p2align 6
pad: ret
.section .text`$B,"xr",discard,${prefix}f
.globl ${prefix}f
${prefix}f: return42
.section .text`$B,"xr",discard,${prefix}g
.globl ${prefix}g
.p2align 6
${prefix}g: return42
"@ | Set-Content -Encoding ASCII functions.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c functions.S -o functions.obj

@'
int f(void), g(void);
int (*volatile p)(void) = f;
int (*volatile q)(void) = g;
int start(void) {
    if (p != q || ((unsigned __int64)p & 63)) return 1;
    return q();
}
'@ | New-TestObject main.c /Zl /GS-

New-TestExe main.obj functions.obj /include:pad '/opt:ref,icf'
Test-ExitCode 42
