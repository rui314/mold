. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

'int f(void); int start(void) { return f(); }' | New-TestObject main.c /Zl /GS-
'int f(void) { return 42; }' | New-TestObject strong.c /Zl /GS-
@"
.weak ${prefix}f
.set ${prefix}f, ${prefix}g
.globl ${prefix}g
${prefix}g:
    ret
"@ | Set-Content -Encoding ASCII weak.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c weak.s -o weak.obj

# Point the alias at its own auxiliary record. Only an alias that
# wins resolution needs a valid target.
$data = [IO.File]::ReadAllBytes('weak.obj')
$weak = Get-WeakExternal $data "${prefix}f"
[BitConverter]::GetBytes([int]($weak.Index + 1)).CopyTo($data, $weak.Aux)
[IO.File]::WriteAllBytes('weak.obj', $data)

Test-LinkError 'weak external refers to an auxiliary record' main.obj weak.obj
New-TestExe main.obj weak.obj strong.obj
Test-ExitCode 42
New-TestExe main.obj strong.obj weak.obj
Test-ExitCode 42
