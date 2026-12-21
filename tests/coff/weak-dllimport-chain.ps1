. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# f is an alias for a weak reference to w. Once we know what w means
# in this object we can resolve the local import __imp_f.
@'
.weak f
.set f, w
.weak w
.set w, g
.globl g
g:
    movl $42, %eax
    ret
'@ | Set-Content -Encoding ASCII weak.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c weak.s -o weak.obj
'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject main.c /GS- /Zl
'int w(void) { return 17; }' | New-TestObject def.c /GS- /Zl

Invoke-Mold /lib /out:def.lib def.obj

# Change w from SEARCH_ALIAS to SEARCH_NOLIBRARY or SEARCH_LIBRARY.
$data = [IO.File]::ReadAllBytes('weak.obj')
$pos = [BitConverter]::ToInt32($data, 8)
$end = $pos + 18 * [BitConverter]::ToInt32($data, 12)
while ($pos -lt $end -and !($data[$pos + 16] -eq 105 -and $data[$pos] -eq [byte][char]'w')) {
    $pos += 18 * (1 + $data[$pos + 17])
}
if ($pos -ge $end) { throw 'missing weak reference to w' }
foreach ($search in 1, 2) {
    $data[$pos + 18 + 4] = $search
    [IO.File]::WriteAllBytes('weak.obj', $data)
    New-TestExe main.obj weak.obj '/opt:ref,icf'
    Test-ExitCode 42
    New-TestExe main.obj weak.obj /alternatename:w=missing '/opt:ref,icf'
    Test-ExitCode 42
    New-TestExe main.obj weak.obj def.obj '/opt:ref,icf'
    Test-ExitCode 17

    # A reference to f must not turn w into an ordinary undefined
    # symbol when searching def.lib. Its own search type still applies.
    New-TestExe main.obj weak.obj def.lib '/opt:ref,icf'
    if ($search -eq 1) { Test-ExitCode 42 } else { Test-ExitCode 17 }
}
