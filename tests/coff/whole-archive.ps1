. "$PSScriptRoot/common.ps1"

# No reference to the registration object. Only /wholearchive should
# make its static initializer run.
'int n = 12; int main(void) { return n; }' | New-TestObject main.cpp /MD
@'
extern int n;
struct Init { Init() { n += 30; } };
Init init;
'@ | New-TestObject init.cpp /MD
Invoke-TestTool lib.exe /nologo /out:extra.lib init.obj

Invoke-Mold /out:test.exe main.obj extra.lib
Test-ExitCode 12
Invoke-Mold /out:test.exe main.obj /wholearchive:extra.lib
Test-ExitCode 42
