. "$PSScriptRoot/common.ps1"

# Never pick an arbitrary overload based on symbol table iteration order.
@'
int answer(int x) { return x; }
int answer(short x) { return x; }
extern "C" int start() { return 0; }
'@ | New-TestObject a.cpp /Zl /GS-
Test-LinkError 'cannot find unique match.*answer' /export:answer a.obj
