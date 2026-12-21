. "$PSScriptRoot/common.ps1"

# The compiler supplies decorated names in .drectve. These exports
# require an exact match even if a C++ definition exists.
@'
#pragma comment(linker, "/export:answer")
int answer(int x) { return x; }
extern "C" int start() { return 0; }
'@ | New-TestObject a.cpp /Zl /GS-
Test-LinkError 'undefined symbol.*answer' a.obj
