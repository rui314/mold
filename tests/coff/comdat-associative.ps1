. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# The two definitions of value have different associated data. In b.obj
# a reference to a local symbol crosses two more sections that come after
# the duplicates. Removing the first pair must not change that reference.
@'
.section .rdata$x,"dr",discard,value
.globl value
value: .long 11
.section .rdata$y,"dr",associative,value
.globl other
other: .long 10
'@ | Set-Content -Encoding ASCII a.s

@'
.section .rdata$x,"dr",discard,value
.globl value
value: .long 1
.section .rdata$y,"dr",associative,value
.globl other
other: .long 2

.section .text$f,"xr",discard,read_local
.globl read_local
read_local:
    movl local(%rip), %eax
    ret
.section .rdata$z,"dr",associative,read_local
local: .long 21
'@ | Set-Content -Encoding ASCII b.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c a.s -o a.obj
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c b.s -o b.obj

@'
extern int value, other;
int read_local(void);
int start(void) { return value + other + read_local(); }
'@ | New-TestObject main.c /Zl /GS-

foreach ($opt in '/opt:ref', '/opt:noref') {
    New-TestExe $opt main.obj a.obj b.obj
    Test-ExitCode 42
    New-TestExe $opt main.obj b.obj a.obj
    Test-ExitCode 24
}
