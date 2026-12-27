. "$PSScriptRoot/common.ps1"

# Turn a small COFF object into a library member for a different machine.
# The machine field comes first in a regular COFF file header.
'int unused(void) { return 1; }' | New-TestObject other.c /Zl /GS-
$bytes = [IO.File]::ReadAllBytes('other.obj')
if ($machine -eq 'x86') {
    $other = 'x64'
    $bytes[0] = 0x64
    $bytes[1] = 0x86
} else {
    $other = 'x86'
    $bytes[0] = 0x4c
    $bytes[1] = 1
}
[IO.File]::WriteAllBytes('other.obj', $bytes)
Invoke-TestTool lib.exe /nologo /out:other.lib /machine:$other other.obj

'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj other.lib
Test-ExitCode 42
Test-LinkError 'incompatible machine' main.obj /wholearchive:other.lib
