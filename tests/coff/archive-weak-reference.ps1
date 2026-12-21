. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# A weak reference to f can use g as a fallback. The reference itself
# must not make the library a provider of f.
'int f(void); int start(void) { return f(); } int g(void) { return 42; }' |
    New-TestObject main.c /Zl /GS-
".weak f`n.set f, g`n.globl tag`ntag: jmp f" | Set-Content -Encoding ASCII weak.s
'int tag(void); int start(void) { return tag(); } int g(void) { return 42; }' |
    New-TestObject direct.c /Zl /GS-
'int f(void) { return 17; }' | New-TestObject def.c /Zl /GS-
Invoke-Mold /lib /out:def.lib def.obj
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c weak.s -o weak.obj

# Clang emits SEARCH_ALIAS. Try SEARCH_NOLIBRARY and SEARCH_LIBRARY
# by changing the Characteristics field of the same auxiliary record.
$data = [IO.File]::ReadAllBytes('weak.obj')
$pos = [BitConverter]::ToInt32($data, 8)
$end = $pos + 18 * [BitConverter]::ToInt32($data, 12)
while ($pos -lt $end -and $data[$pos + 16] -ne 105) {
    $pos += 18 * (1 + $data[$pos + 17])
}
if ($pos -ge $end) { throw 'missing weak external' }
# The assembler may already have resolved the jump to g. Point the
# relocation in .text back at the weak symbol f.
$index = [int](($pos - [BitConverter]::ToInt32($data, 8)) / 18)
$reloc = [BitConverter]::ToInt32($data, 20 + 24)
if (!$reloc) { throw 'missing relocation' }
[BitConverter]::GetBytes($index).CopyTo($data, $reloc + 4)
foreach ($search in 1, 2) {
    $data[$pos + 18 + 4] = $search
    [IO.File]::WriteAllBytes('weak.obj', $data)
    Invoke-Mold /lib /out:weak.lib weak.obj
    Test-LinkError 'undefined symbol: f' main.obj weak.lib
    Test-LinkError 'undefined symbol: f' main.obj weak.lib /include:tag
    Test-LinkError 'undefined symbol: f' direct.obj weak.lib /include:f

    # Only the weak reference remains. It can use g, or it can search
    # for f in def.lib if the search type permits it.
    New-TestExe direct.obj weak.lib /opt:noref
    Test-ExitCode 42
    New-TestExe direct.obj weak.lib def.lib /opt:ref
    if ($search -eq 1) { Test-ExitCode 42 } else { Test-ExitCode 17 }
}
