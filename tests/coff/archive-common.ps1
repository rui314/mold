. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

'extern int v; int start(void) { return v; }' | New-TestObject main.c /Zl /GS-
'int v = 42;' | New-TestObject strong.c /Zl /GS-
'int v;' | Set-Content -Encoding ASCII small.c
@'
#pragma comment(lib, "must-not-open.lib")
int v[8];
'@ | Set-Content -Encoding ASCII big.c
foreach ($name in 'small', 'big') {
    Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -fcommon -c "$name.c" -o "$name.obj"
}
foreach ($name in 'strong', 'small', 'big') {
    Invoke-Mold /lib "/out:$name.lib" "$name.obj"
}

# Library order wins over both strength and size.
New-TestExe main.obj small.lib strong.lib big.lib
Test-ExitCode 0
New-TestExe main.obj strong.lib small.lib
Test-ExitCode 42
New-TestExe main.obj small.lib big.lib
Test-ExitCode 0

# A selected COMMON satisfies references regardless of archive order.
# A selected regular definition still overrides the COMMON.
New-TestExe main.obj strong.lib small.obj
Test-ExitCode 0
New-TestExe main.obj small.obj strong.obj
Test-ExitCode 42
