. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# A pairwise size comparison between ANY and LARGEST would make this
# choice depend on the order in which we compare the three candidates.
# Prefer LARGEST to ANY, then compare sizes between LARGEST copies.
@"
.section .rdata`$v,"dr",discard,${prefix}value
.globl ${prefix}value
${prefix}value: .long 11
"@ | Set-Content -Encoding ASCII a.s
@"
.section .rdata`$v,"dr",discard,${prefix}value
.globl ${prefix}value
${prefix}value: .long 22,0,0
"@ | Set-Content -Encoding ASCII b.s
@"
.section .rdata`$v,"dr",largest,${prefix}value
.globl ${prefix}value
${prefix}value: .long 42,0
"@ | Set-Content -Encoding ASCII c.s
@"
.section .rdata`$v,"dr",largest,${prefix}value
.globl ${prefix}value
${prefix}value: .long 56,0,0,0
"@ | Set-Content -Encoding ASCII d.s
foreach ($file in 'a', 'b', 'c', 'd') {
    Invoke-TestTool clang.exe --target=$env:TRIPLE -c "$file.s" -o "$file.obj"
}
'extern int value; int start(void) { return value; }' | New-TestObject main.c /Zl /GS-

New-TestExe main.obj a.obj b.obj c.obj
Test-ExitCode 42
New-TestExe main.obj c.obj b.obj a.obj
Test-ExitCode 42
New-TestExe main.obj c.obj d.obj
Test-ExitCode 56
New-TestExe main.obj d.obj c.obj
Test-ExitCode 56
