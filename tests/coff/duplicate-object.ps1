. "$PSScriptRoot/common.ps1"

'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-

# All four arguments name the same object. Only the first one counts.
New-TestExe main.obj main.obj .\main.obj MAIN
Test-ExitCode 42

# Two files with the same basename are still distinct inputs.
New-Item -ItemType Directory other | Out-Null
Copy-Item main.obj other\main.obj
Test-LinkError "duplicate symbol: ${prefix}start" main.obj other\main.obj
