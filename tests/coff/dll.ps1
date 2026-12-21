. "$PSScriptRoot/common.ps1"

# Call a DLL function both through __imp_f and through a direct call
# to the import thunk. Import data from the same DLL.
@'
__declspec(dllexport) int value = 12;
__declspec(dllexport) int f(void) { return 15; }
'@ | New-TestObject a.c /Zl /GS-
Invoke-Mold /out:a.dll /dll /noentry a.obj /implib:custom.lib

'int f(void); int call(void) { return f(); }' | New-TestObject b.c /Zl /GS-
@'
__declspec(dllimport) extern int value;
__declspec(dllimport) int f(void);
int call(void);
int start(void) { return value + call() + f(); }
'@ | New-TestObject main.c /Zl /GS-

New-TestExe main.obj b.obj custom.lib
Test-ExitCode 42
