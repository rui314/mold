. "$PSScriptRoot/common.ps1"

# MSBuild's Lib task names the output but does not pass /lib.
'int answer(void) { return 42; }' | New-TestObject answer.c /Zl /GS-
'int answer(void); int start(void) { return answer(); }' | New-TestObject main.c /Zl /GS-

$lib = $env:mold.Replace('mold-link.exe', 'mold-lib.exe')
Copy-Item $env:mold LIB.EXE
foreach ($tool in $lib, '.\LIB.EXE') {
    Invoke-TestTool $tool /nologo /machine:$machine /out:answer.lib answer.obj
    New-TestExe main.obj answer.lib
    Test-ExitCode 42
    Remove-Item answer.lib
}
