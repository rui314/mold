. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe
Skip-IfToolMissing llvm-ar.exe

# A weak external that resolves to a native definition through an incompatible
# member isn't a candidate for an undecorated export.
@'
.weak "?answer@@YAHXZ"
.set "?answer@@YAHXZ", middle
'@ | Set-Content -Encoding ASCII alias.s
@"
.weak middle
.set middle, ${prefix}actual
"@ | Set-Content -Encoding ASCII middle.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c alias.s -o alias.obj
$other = if ($machine -eq 'x86') { 'x86_64' } else { 'i686' }
Invoke-TestTool clang.exe "--target=$other-pc-windows-msvc" -c middle.s -o middle.obj
Invoke-TestTool llvm-ar.exe rcs mixed.lib alias.obj middle.obj

@'
extern "C" int actual() { return 1; }
namespace ns { int answer() { return 42; } }
'@ | New-TestObject provider.cpp /Zl /GS-
Invoke-Mold /dll /noentry /out:api.dll /export:answer provider.obj mixed.lib

@'
namespace ns { __declspec(dllimport) int answer(); }
extern "C" int start() { return ns::answer(); }
'@ | New-TestObject main.cpp /Zl /GS-
New-TestExe main.obj api.lib
Test-ExitCode 42
