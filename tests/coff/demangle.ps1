. "$PSScriptRoot/common.ps1"

@'
namespace demo { int missing(int); }
extern "C" int start() { return demo::missing(42); }
'@ | New-TestObject a.cpp /GS- /Zl
Test-LinkError 'undefined symbol: .*demo::missing\(int\)' a.obj
