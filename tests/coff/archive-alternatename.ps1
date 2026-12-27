. "$PSScriptRoot/common.ps1"

# Selecting trigger pulls in the real definition of dispatch via
# /defaultlib. Even the directives of fallback must remain unused.
@"
#pragma comment(linker, "/alternatename:${prefix}dispatch=${prefix}fallback")
int dispatch(void); int start(void) { return dispatch(); }
"@ | New-TestObject main.c /Zl /GS-
@'
#pragma comment(lib, "real.lib")
int trigger(void) { return 1; }
'@ | New-TestObject trigger.c /Zl /GS-
'int dispatch(void) { return 42; }' | New-TestObject real.c /Zl /GS-
@'
#pragma comment(lib, "must-not-open.lib")
int fallback(void) { return 5; }
'@ | New-TestObject fallback.c /Zl /GS-
foreach ($name in 'trigger', 'real', 'fallback') {
    Invoke-Mold /lib "/out:$name.lib" "$name.obj"
}
foreach ($threads in 1, 4) {
    New-TestExe main.obj fallback.lib trigger.lib /include:${prefix}trigger "/threads:$threads"
    Test-ExitCode 42
}
Test-LinkError 'must-not-open.lib' main.obj fallback.lib trigger.lib

# A direct reference to fallback itself always extracts it.
Test-LinkError 'must-not-open.lib' main.obj fallback.lib trigger.lib /include:${prefix}trigger /include:${prefix}fallback
