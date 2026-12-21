. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# A weak reference to f can use g as a fallback. The reference itself
# must not make the library a provider of f.
'int f(void); int start(void) { return f(); } int g(void) { return 42; }' |
    New-TestObject main.c /Zl /GS-
".weak f`n.set f, g`n.globl tag`ntag: ret" | Set-Content -Encoding ASCII weak.s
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
foreach ($search in 1, 2) {
    $data[$pos + 18 + 4] = $search
    [IO.File]::WriteAllBytes('weak.obj', $data)
    Invoke-Mold /lib /out:weak.lib weak.obj
    Test-LinkError 'undefined symbol: f' main.obj weak.lib
}
