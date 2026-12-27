. "$PSScriptRoot/common.ps1"

# No symbol table mentions launch. The only reference is in .drectve,
# and the fallback requires extracting an archive member.
@"
#pragma comment(linker, "/entry:launch")
#pragma comment(linker, "/alternatename:${prefix}launch=${prefix}actual")
"@ | New-TestObject opts.c /Zl /GS-
@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void actual(void) { ExitProcess(42); }
'@ | New-TestObject start.c /Zl /GS-
Invoke-Mold /lib /out:start.lib start.obj
Invoke-Mold /subsystem:console /out:test.exe opts.obj start.lib kernel32.lib
Test-ExitCode 42
