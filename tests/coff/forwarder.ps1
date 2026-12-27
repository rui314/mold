. "$PSScriptRoot/common.ps1"

'int f(void) { return 40; } int g(void) { return 2; }' | New-TestObject origin.c /Zl /GS-
Invoke-Mold /dll /noentry /out:origin.dll /export:f '/export:g,@7,NONAME' origin.obj

# A DLL can forward exports by name and ordinal without any object files
# or an import library for the target. Its name comes from the .def file.
@'
EXPORTS
  by_name=origin.f
  by_ordinal=origin.#7
'@ | Set-Content -Encoding ASCII relay.def
Invoke-Mold /dll /noentry /machine:$machine /def:relay.def

@'
int by_name(void);
__declspec(dllimport) int by_ordinal(void);
int start(void) { return by_name() + by_ordinal(); }
'@ | New-TestObject main.c /Zl /GS-
New-TestExe main.obj relay.lib
Test-ExitCode 42
