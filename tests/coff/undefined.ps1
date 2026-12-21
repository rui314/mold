. "$PSScriptRoot/common.ps1"

'extern int missing(void); int start(void) { return missing(); }' | New-TestObject a.c /Zl /GS-
Test-LinkError 'undefined symbol: missing' a.obj
