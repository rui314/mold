. "$PSScriptRoot/common.ps1"

@'
#pragma detect_mismatch("my-key", "one")
int start(void) { return 0; }
'@ | New-TestObject a.c /Zl /GS-
@'
#pragma detect_mismatch("my-key", "two")
int other(void) { return 0; }
'@ | New-TestObject b.c /Zl /GS-
Test-LinkError 'mismatch detected for my-key' a.obj b.obj
