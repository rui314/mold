. "$PSScriptRoot/common.ps1"

# Preserve the reproducer even when symbol resolution fails.
'int missing(void); int start(void) { return missing(); }' | New-TestObject main.c /Zl /GS-
$env:MOLD_REPRO = '1'
Test-LinkError "undefined symbol: ${prefix}missing" main.obj
Invoke-TestTool tar.exe -xf bad.exe.repro.tar
Remove-Item main.obj
Set-Location bad.exe.repro
Test-LinkError "undefined symbol: ${prefix}missing" '@response.txt'
if (Test-Path '*.repro.tar') { throw 'MOLD_REPRO caused a nested archive' }
