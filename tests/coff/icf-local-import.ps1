. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The defining object takes neither address. The other object only
# refers to __imp_a and __imp_b, so its .llvm_addrsig can be empty too.
'const int a = 42, b = 42;' | Set-Content -Encoding ASCII data.c
@'
extern __declspec(dllimport) const int a, b;
int start(void) {
    const int *volatile p = &a;
    return p == &b;
}
'@ | Set-Content -Encoding ASCII main.c
$flags = '--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/Gw', '/c'
Invoke-TestTool clang.exe @flags main.c data.c

New-TestExe main.obj data.obj '/opt:ref,icf'
Test-ExitCode 0

# The local definitions can also be reached through aliases.
Invoke-TestTool clang.exe @flags /Da=x /Db=y main.c
New-TestExe main.obj data.obj /alternatename:${prefix}x=${prefix}a /alternatename:${prefix}y=${prefix}b '/opt:ref,icf'
Test-ExitCode 0
