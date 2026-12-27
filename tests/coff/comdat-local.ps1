. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The COMDAT key is local, so the two copies have distinct keys. The
# external symbol that follows the key conflicts with its other copy.
@"
.section .data`$x,"dw",discard,key
key:
.globl ${prefix}value
${prefix}value:
.long 42
"@ | Set-Content -Encoding ASCII a.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c a.s -o a.obj
Copy-Item a.obj b.obj
'extern int value; int start(void) { return value; }' | New-TestObject main.c /Zl /GS-
Test-LinkError "duplicate symbol: ${prefix}value" main.obj a.obj b.obj
