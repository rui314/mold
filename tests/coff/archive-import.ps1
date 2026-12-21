. "$PSScriptRoot/common.ps1"

# Both libraries supply f. Pulling in g also brings in a definition
# of f before we follow the reference from the third library.
'__declspec(dllexport) int f(void) { return 5; }' | New-TestObject dll.c /Zl /GS-
Invoke-Mold /dll /noentry /out:other.dll dll.obj
'int f(void) { return 40; } int g(void) { return 2; }' | New-TestObject local.c /Zl /GS-
'int f(void); int h(void) { return f(); }' | New-TestObject caller.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:local.lib local.obj
Invoke-TestTool lib.exe /nologo /out:caller.lib caller.obj

'int g(void), h(void); int start(void) { return g() + h(); }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj other.lib local.lib caller.lib /opt:noref
Test-ExitCode 42
if (Test-FileContains test.exe 'other.dll') { throw 'unexpected dependency on other.dll' }

# If no other symbol needs local.obj, the first library wins.
'int h(void); int start(void) { return h(); }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj other.lib local.lib caller.lib /opt:noref
Test-ExitCode 5
