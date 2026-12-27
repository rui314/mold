. "$PSScriptRoot/common.ps1"

# Windows PowerShell reads scripts without a BOM using the system code
# page. Construct a non-ASCII name explicitly, and encode the response
# file in UTF-16 as rustc and MSVC do.
@'
__declspec(dllimport) void __stdcall ExitProcess(unsigned);
void start(void) { ExitProcess(42); }
'@ | New-TestObject a.c /Zl /GS-

$name = "file with $([char]0x96ea).obj"
Rename-Item a.obj $name
@"
/entry:start /subsystem:console /out:"my program.exe"
"$name" kernel32.lib
"@ | Set-Content -Encoding Unicode args.rsp

Invoke-Mold '@args.rsp'
Test-ExitCode 42 '.\my program.exe'
