. "$PSScriptRoot/common.ps1"

# Turn a small COFF object into a library member for a different machine.
# The machine field comes first in a regular COFF file header.
'int unused(void) { return 1; }' | New-TestObject other.c /Zl /GS-
$bytes = [IO.File]::ReadAllBytes('other.obj')
$bytes[0] = 0x4c
$bytes[1] = 1
[IO.File]::WriteAllBytes('other.obj', $bytes)
Invoke-TestTool lib.exe /nologo /out:x86.lib /machine:x86 other.obj

'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj x86.lib
Test-ExitCode 42
Test-LinkError 'incompatible machine' main.obj /wholearchive:x86.lib
