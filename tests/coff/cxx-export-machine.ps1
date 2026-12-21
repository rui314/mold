. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue) -or
    !(Get-Command llvm-ar.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe or llvm-ar.exe unavailable, skipped'
    exit 0
}

# A weak external that resolves to an x64 definition through an i386
# member isn't a candidate for an undecorated x64 export.
@'
.weak "?answer@@YAHXZ"
.set "?answer@@YAHXZ", middle
'@ | Set-Content -Encoding ASCII alias.s
@'
.weak middle
.set middle, actual
'@ | Set-Content -Encoding ASCII middle.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c alias.s -o alias.obj
Invoke-TestTool clang.exe --target=i686-pc-windows-msvc -c middle.s -o middle.obj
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
