. "$PSScriptRoot/common.ps1"

# The same export may appear again in a newly extracted member. It must
# not produce duplicate diagnostics for the same unresolved name.
@'
#pragma comment(linker, "/export:missing")
int start(void) { return 0; }
'@ | New-TestObject main.c /Zl /GS-
@'
#pragma comment(linker, "/export:missing")
int trigger(void) { return 0; }
'@ | New-TestObject extra.c /Zl /GS-
Invoke-Mold /lib /out:extra.lib extra.obj
$log = Test-LinkError 'undefined symbol: missing' main.obj extra.lib /include:${prefix}trigger
if ([regex]::Matches($log, 'undefined symbol: missing').Count -ne 1) { throw $log }
