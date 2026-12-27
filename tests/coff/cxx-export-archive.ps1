. "$PSScriptRoot/common.ps1"

# A plain /export must pull in the member defining the matching C++
# function. Its namespace is part of the import symbol.
'namespace ns { int answer(int x) { return x + 2; } }' | New-TestObject a.cpp /Zl /GS-
Invoke-Mold /lib /out:provider.lib a.obj
Invoke-Mold /machine:$machine /dll /noentry /out:api.dll /export:answer provider.lib

@'
namespace ns { __declspec(dllimport) int answer(int); }
extern "C" int start() { return ns::answer(40); }
'@ | New-TestObject main.cpp /Zl /GS-
New-TestExe main.obj api.lib
Test-ExitCode 42
