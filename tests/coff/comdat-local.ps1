. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# The COMDAT key is local, so the two copies have distinct keys. The
# external symbol that follows the key conflicts with its other copy.
@'
.section .data$x,"dw",discard,key
key:
.globl value
value:
.long 42
'@ | Set-Content -Encoding ASCII a.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c a.s -o a.obj
Copy-Item a.obj b.obj
'extern int value; int start(void) { return value; }' | New-TestObject main.c /Zl /GS-
Test-LinkError 'duplicate symbol: value' main.obj a.obj b.obj
