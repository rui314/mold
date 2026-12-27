. "$PSScriptRoot/common.ps1"

# An unrelated root can bring in the exact name. A C++ overload must
# neither cause a premature ambiguity nor pull in a library member.
@'
int answer(int x) { return x; }
int answer(short x) { return x; }
'@ | New-TestObject overload.cpp /Zl /GS-
@'
#pragma comment(lib, "must-not-open.lib")
int answer() { return 7; }
'@ | New-TestObject unused.cpp /Zl /GS-
Invoke-Mold /lib /out:unused.lib unused.obj
@'
#pragma comment(linker, "/defaultlib:exact.lib")
int trigger(void) { return 1; }
'@ | New-TestObject trigger.c /Zl /GS-
@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void answer(void) { ExitProcess(42); }
'@ | New-TestObject exact.c /Zl /GS-
Invoke-Mold /lib /out:exact.lib exact.obj
Invoke-Mold /lib /out:trigger.lib trigger.obj

@'
__declspec(dllimport) void answer(void);
int start(void) { answer(); return 0; }
'@ | New-TestObject user.c /Zl /GS-

foreach ($provider in 'overload.obj', 'unused.lib') {
    $inputs = @("/machine:$machine", "/include:${prefix}trigger", $provider, 'trigger.lib', 'kernel32.lib')
    Invoke-Mold /entry:answer /subsystem:console /out:test.exe @inputs
    Test-ExitCode 42

    Invoke-Mold /dll /noentry /export:answer /out:api.dll @inputs
    New-TestExe user.obj api.lib
    Test-ExitCode 42
}

# A direct reference must still select the member.
Test-LinkError 'must-not-open.lib' /machine:$machine /include:${prefix}trigger "/include:?answer@@YAHXZ" unused.lib trigger.lib
