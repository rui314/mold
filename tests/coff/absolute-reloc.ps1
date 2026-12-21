. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The assembler must emit both relocations, so define the absolute
# symbol in a separate object. Its value is independent of the image base.
@'
.globl absolute
.set absolute, 0x12345678
'@ | Set-Content -Encoding ASCII abs.s
@'
.text
.globl start
start:
    leaq absolute(%rip), %rax
    cmpq $0x12345678, %rax
    jne fail
    cmpl $0x02345678, relative(%rip)
    jne fail
    movl $42, %eax
    retq
fail:
    xorl %eax, %eax
    retq
.data
relative:
    .long absolute@IMGREL
'@ | Set-Content -Encoding ASCII main.s

Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c abs.s -o abs.obj
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c main.s -o main.obj
New-TestExe /fixed /dynamicbase:no /base:0x10000000 main.obj abs.obj
Test-ExitCode 42
