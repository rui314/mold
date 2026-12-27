. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The alias and the definition can come from different members. Both
# must be extracted even though the caller names only __imp_f.
'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject main.c /Zl /GS-
".weak ${prefix}f`n.set ${prefix}f, ${prefix}g" | Set-Content -Encoding ASCII a.s
".weak ${prefix}g`n.set ${prefix}g, ${prefix}f" | Set-Content -Encoding ASCII b.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c a.s -o a.obj
Invoke-TestTool clang.exe --target=$env:TRIPLE -c b.s -o b.obj
'int g(void) { return 17; }' | New-TestObject def.c /Zl /GS- /Gy
Invoke-Mold /lib /out:alias.lib a.obj def.obj
New-TestExe main.obj alias.lib /opt:ref
Test-ExitCode 17

# A cycle in unextracted members should matter only if referenced.
'int start(void) { return 42; }' | New-TestObject other.c /Zl /GS-
Invoke-Mold /lib /out:cycle.lib main.obj a.obj b.obj
New-TestExe other.obj cycle.lib
Test-ExitCode 42
Test-LinkError 'cyclic alias' other.obj cycle.lib /include:${prefix}f
