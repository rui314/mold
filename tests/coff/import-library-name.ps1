. "$PSScriptRoot/common.ps1"

# /out selects the library file. The DLL name comes from LIBRARY or
# from the .def filename when LIBRARY is absent.
'int answer(void) { return 42; }' | New-TestObject answer.c /Zl /GS-
Invoke-Mold /dll /noentry /noimplib /out:provider.dll /export:answer answer.obj
'int answer(void); int start(void) { return answer(); }' | New-TestObject main.c /Zl /GS-

'EXPORTS answer' | Set-Content -Encoding ASCII provider.def
Invoke-Mold /lib /machine:$machine /def:provider.def /out:client.lib
if (!(Test-FileContains client.lib 'provider.dll')) { throw 'expected provider.dll' }
New-TestExe main.obj client.lib
Test-ExitCode 42

'LIBRARY provider', 'EXPORTS answer' | Set-Content -Encoding ASCII alternate.def
Invoke-Mold /lib /machine:$machine /def:alternate.def
New-TestExe main.obj alternate.lib
Test-ExitCode 42
