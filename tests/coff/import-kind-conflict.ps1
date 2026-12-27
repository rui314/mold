. "$PSScriptRoot/common.ps1"

# A data import defines only __imp_f. Extracting another library's
# function import for a direct call to f defines __imp_f again.
'__declspec(dllexport) int f = 19;' | New-TestObject data.c /Zl /GS-
'__declspec(dllexport) int f(void) { return 21; }' | New-TestObject code.c /Zl /GS-
Invoke-TestTool link.exe /nologo /dll /noentry /out:data.dll /implib:data.lib data.obj
Invoke-TestTool link.exe /nologo /dll /noentry /out:code.dll /implib:code.lib code.obj

'int f(void); int indirect(void); int start(void) { return f() + indirect(); }' |
    New-TestObject direct.c /Zl /GS-
'__declspec(dllimport) int f(void); int indirect(void) { return f(); }' |
    New-TestObject indirect.c /Zl /GS-

Test-LinkError "duplicate symbol: __imp_${prefix}f" direct.obj indirect.obj data.lib code.lib

# The function import alone satisfies both references in this order.
New-TestExe direct.obj indirect.obj code.lib data.lib
Test-ExitCode 42
if (Test-FileContains test.exe 'data.dll') { throw 'unexpected dependency on data.dll' }
