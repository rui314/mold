. "$PSScriptRoot/common.ps1"

'int conflict = 42; int start(void) { return conflict; }' | New-TestObject a.c /Zl /GS-
'int conflict = 2;' | New-TestObject b.c /Zl /GS-
Test-LinkError "duplicate symbol: ${prefix}conflict" a.obj b.obj
