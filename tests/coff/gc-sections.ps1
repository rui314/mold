. "$PSScriptRoot/common.ps1"

@'
int start(void) { return 42; }
__declspec(selectany) char other[] = "gc-unreferenced";
'@ | New-TestObject a.c /Gy /GS- /Zl

New-TestExe a.obj /opt:ref
Test-ExitCode 42
if (Test-FileContains test.exe gc-unreferenced) { throw 'dead data survived' }

New-TestExe a.obj /opt:ref /include:${prefix}other
Test-ExitCode 42
if (!(Test-FileContains test.exe gc-unreferenced)) { throw 'ignored /include' }

New-TestExe a.obj /opt:noref
Test-ExitCode 42
if (!(Test-FileContains test.exe gc-unreferenced)) { throw 'ignored /opt:noref' }
