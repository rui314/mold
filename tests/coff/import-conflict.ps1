. "$PSScriptRoot/common.ps1"

'__declspec(dllexport) int f(void) { return 7; }' | New-TestObject dll.c /Zl /GS-
Invoke-Mold /dll /noentry /out:other.dll dll.obj
'int f(void) { return 31; }' | New-TestObject local.c /Zl /GS-
'int f(void); int start(void) { return f(); }' | New-TestObject direct.c /Zl /GS-
'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject indirect.c /Zl /GS-

# With only a direct call, the local definition keeps the import lazy.
New-TestExe other.lib direct.obj local.obj
Test-ExitCode 31
if (Test-FileContains test.exe 'other.dll') { throw 'unexpected dependency on other.dll' }

# Without the library, __imp_f can point to the local function.
New-TestExe indirect.obj local.obj
Test-ExitCode 31

# If __imp_f pulls in a short import, its thunk also defines f.
Test-LinkError "duplicate symbol: ${prefix}f" indirect.obj local.obj other.lib
Test-LinkError "duplicate symbol: ${prefix}f" other.lib indirect.obj local.obj
Test-LinkError "duplicate symbol: ${prefix}f" direct.obj local.obj other.lib /include:__imp_${prefix}f
