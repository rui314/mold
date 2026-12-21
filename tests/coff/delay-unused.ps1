. "$PSScriptRoot/common.ps1"

# An application can have a common list of /delayload options for all
# its DLLs, including ones that make no calls to the named library.
'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj /delayload:user32.dll /ignore:4199 /opt:noref
Test-ExitCode 42
