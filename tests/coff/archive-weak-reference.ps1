. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# A weak reference to f can use g as a fallback. The reference itself
# must not make the library a provider of f.
'int f(void); int start(void) { return f(); } int g(void) { return 42; }' |
    New-TestObject main.c /Zl /GS-
$jump = if ($machine -eq 'arm64') { 'b' } else { 'jmp' }
".weak ${prefix}f`n.set ${prefix}f, ${prefix}g`n.globl ${prefix}tag`n${prefix}tag: $jump ${prefix}f" | Set-Content -Encoding ASCII weak.s
'int tag(void); int start(void) { return tag(); } int g(void) { return 42; }' |
    New-TestObject direct.c /Zl /GS-
'int f(void) { return 17; }' | New-TestObject def.c /Zl /GS-
Invoke-Mold /lib /out:def.lib def.obj
Invoke-TestTool clang.exe --target=$env:TRIPLE -c weak.s -o weak.obj

# Clang emits SEARCH_ALIAS. Try SEARCH_NOLIBRARY and SEARCH_LIBRARY
# by changing the Characteristics field of the same auxiliary record.
$data = [IO.File]::ReadAllBytes('weak.obj')
$weak = Get-WeakExternal $data "${prefix}f"
# The assembler may already have resolved the jump to g. Point the
# relocation in .text back at the weak symbol f.
$reloc = [BitConverter]::ToInt32($data, 20 + 24)
if (!$reloc) { throw 'missing relocation' }
[BitConverter]::GetBytes($weak.Index).CopyTo($data, $reloc + 4)
foreach ($search in 1, 2) {
    $data[$weak.Aux + 4] = $search
    [IO.File]::WriteAllBytes('weak.obj', $data)
    Invoke-Mold /lib /out:weak.lib weak.obj
    Test-LinkError "undefined symbol: ${prefix}f" main.obj weak.lib
    Test-LinkError "undefined symbol: ${prefix}f" main.obj weak.lib /include:${prefix}tag
    Test-LinkError "undefined symbol: ${prefix}f" direct.obj weak.lib /include:${prefix}f

    # Only the weak reference remains. It can use g, or it can search
    # for f in def.lib if the search type permits it.
    New-TestExe direct.obj weak.lib /opt:noref
    Test-ExitCode 42
    New-TestExe direct.obj weak.lib def.lib /opt:ref
    if ($search -eq 1) { Test-ExitCode 42 } else { Test-ExitCode 17 }
}
