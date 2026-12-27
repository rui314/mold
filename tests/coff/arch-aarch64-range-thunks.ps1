. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Two forward calls to the same global function and a backward tail
# call to a file-local function. Each branch crosses more than 128 MiB.
@'
.section .text$a,"xr"
.globl start
start:
    stp x29, x30, [sp, #-16]!
    mov w0, #38
    bl far
    bl far
    ldp x29, x30, [sp], #16
    ret

local:
    add w0, w0, #1
    ret

.section .text$b,"xr"
.space 0x8000000

.section .text$c,"xr"
.globl far
far:
    add w0, w0, #1
    b local
'@ | Set-Content -Encoding ASCII long.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c long.s -o long.obj
New-TestExe long.obj
Test-ExitCode 42
