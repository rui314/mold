. "$PSScriptRoot/common.ps1"

'int start(void) { return 42; }' | New-TestObject a.c /Zl /GS-
New-TestExe a.obj /FUNCTIONPADMIN /swaprun:net /mapinfo:exports /errorlimit:1
Test-ExitCode 42

Test-LinkError 'ignoring unsupported /functionpadmin' a.obj /functionpadmin:16 /wx
