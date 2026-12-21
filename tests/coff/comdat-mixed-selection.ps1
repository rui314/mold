. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Apply selection in input order. The first two definitions use ANY,
# so the smaller first definition survives. The third uses LARGEST,
# and is larger than the survivor but smaller than the discarded one.
@'
.section .rdata$v,"dr",discard,value
.globl value
value: .long 11
'@ | Set-Content -Encoding ASCII a.s
@'
.section .rdata$v,"dr",discard,value
.globl value
value: .long 22,0,0
'@ | Set-Content -Encoding ASCII b.s
@'
.section .rdata$v,"dr",largest,value
.globl value
value: .long 42,0
'@ | Set-Content -Encoding ASCII c.s
foreach ($file in 'a', 'b', 'c') {
    Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c "$file.s" -o "$file.obj"
}
'extern int value; int start(void) { return value; }' | New-TestObject main.c /Zl /GS-

foreach ($threads in 1, 4) {
    New-TestExe main.obj a.obj b.obj c.obj "/threads:$threads" /debug:none
    Test-ExitCode 42
    New-TestExe main.obj b.obj a.obj c.obj "/threads:$threads" /debug:none
    Test-ExitCode 22
}
