. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Leave a single byte before the less aligned function. Folding must
# preserve the stronger alignment even if the first copy survives.
@'
.section .text$A,"xr",discard,pad
.globl pad
.p2align 6
pad: ret
.section .text$B,"xr",discard,f
.globl f
f: movl $42, %eax
   ret
.section .text$B,"xr",discard,g
.globl g
.p2align 6
g: movl $42, %eax
   ret
'@ | Set-Content -Encoding ASCII functions.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c functions.s -o functions.obj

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
