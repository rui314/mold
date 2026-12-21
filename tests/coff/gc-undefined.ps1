. "$PSScriptRoot/common.ps1"

# The first occurrence of missing is in dead code. Report the reference
# that survives garbage collection, regardless of which thread found it.
'int missing(void); int dead(void) { return missing(); }' | New-TestObject a.c /Gy /Zl /GS-
'int missing(void); int start(void) { return missing(); }' | New-TestObject b.c /Gy /Zl /GS-

Test-LinkError 'referenced by b\.obj' a.obj b.obj /opt:ref
Test-LinkError 'referenced by a\.obj' a.obj b.obj /opt:noref
