. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The two definitions of value have different associated data. In b.obj
# a reference to a local symbol crosses two more sections that come after
# the duplicates. Removing the first pair must not change that reference.
@"
.section .rdata`$x,"dr",discard,${prefix}value
.globl ${prefix}value
${prefix}value: .long 11
.section .rdata`$y,"dr",associative,${prefix}value
.globl ${prefix}other
${prefix}other: .long 10
"@ | Set-Content -Encoding ASCII a.s

@"
.section .rdata`$x,"dr",discard,${prefix}value
.globl ${prefix}value
${prefix}value: .long 1
.section .rdata`$y,"dr",associative,${prefix}value
.globl ${prefix}other
${prefix}other: .long 2

.section .text`$f,"xr",discard,${prefix}read_local
.globl ${prefix}read_local
${prefix}read_local:
#ifdef __aarch64__
    adrp x0, local
    ldr w0, [x0, :lo12:local]
#elif defined(__i386__)
    movl local, %eax
#else
    movl local(%rip), %eax
#endif
    ret
.section .rdata`$z,"dr",associative,${prefix}read_local
local: .long 21
"@ | Set-Content -Encoding ASCII b.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c a.s -o a.obj
Invoke-TestTool clang.exe --target=$env:TRIPLE -c b.S -o b.obj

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
