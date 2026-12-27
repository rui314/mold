. "$PSScriptRoot/common.ps1"

# An alias initially names an import. Loading trigger brings in an
# ordinary definition of dispatch, which in turn needs a new member.
'__declspec(dllexport) int fallback(void) { return 5; }' | New-TestObject dll.c /Zl /GS-
Invoke-TestTool link.exe /nologo /dll /noentry /out:other.dll /implib:other.lib dll.obj
@"
#pragma comment(linker, "/alternatename:${prefix}dispatch=${prefix}fallback")
int dispatch(void);
int start(void) { return dispatch(); }
"@ | New-TestObject main.c /Zl /GS-
@'
#pragma comment(linker, "/defaultlib:replace.obj")
int trigger(void) { return 1; }
'@ | New-TestObject trigger.c /Zl /GS-
'int value(void); int dispatch(void) { return value(); }' | New-TestObject replace.c /Zl /GS-
'int value(void) { return 42; }' | New-TestObject value.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:extra.lib trigger.obj value.obj

New-TestExe main.obj other.lib extra.lib /opt:noref
Test-ExitCode 5
foreach ($n in 1, 4) {
    New-TestExe main.obj other.lib extra.lib /include:${prefix}trigger /opt:noref "/threads:$n"
    Test-ExitCode 42
    if (Test-FileContains test.exe 'other.dll') { throw 'stale reference to fallback' }
}
