. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-
@'
.weak f
.set f, g
.globl tag
tag:
    ret
.globl g
g:
    ret
'@ | Set-Content -Encoding ASCII weak.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c weak.s -o weak.obj

# Turn f into a private reference with an invalid fallback. An archive
# member that is never selected does not need this record.
$data = [IO.File]::ReadAllBytes('weak.obj')
$weak = Get-WeakExternal $data f
[BitConverter]::GetBytes([int]($weak.Index + 1)).CopyTo($data, $weak.Aux)
foreach ($search in 1, 2) {
    $data[$weak.Aux + 4] = $search
    [IO.File]::WriteAllBytes('weak.obj', $data)
    Invoke-Mold /lib /out:weak.lib weak.obj
    New-TestExe main.obj weak.lib
    Test-ExitCode 42
    Test-LinkError 'weak external refers to an auxiliary record' main.obj weak.lib /include:tag
}
