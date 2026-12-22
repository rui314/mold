. "$PSScriptRoot/common.ps1"

'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj /debug:none
Test-ExitCode 42

# The reserved field e_res2 starts at offset 40 in IMAGE_DOS_HEADER.
$version = (Invoke-Mold --version).Split(' ')[1]
$exe = [IO.File]::ReadAllBytes('test.exe')
$tag = [Text.Encoding]::ASCII.GetString($exe, 40, 20).TrimEnd([char]0)
if ($tag -cne "mold $version") { throw "unexpected linker version '$tag'" }
