. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Only a discarded COMDAT refers to the cycle. Neither ICF's address
# significance scan nor LTO's symbol preservation pass should follow it.
@"
.text
.globl ${prefix}start
${prefix}start:
#ifdef __aarch64__
    mov w0, #42
#else
    movl `$42, %eax
#endif
    ret
.section .text`$dead,"xr",discard,dead
.globl dead
dead:
    $ptr aa
.weak aa
"@ | Set-Content -Encoding ASCII main.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c main.S -o main.obj

# The assembler rejects cycles. Make the weak external point to itself.
$data = [IO.File]::ReadAllBytes('main.obj')
foreach ($weak in (Get-WeakExternal $data)) {
    [BitConverter]::GetBytes($weak.Index).CopyTo($data, $weak.Aux)
}
[IO.File]::WriteAllBytes('main.obj', $data)

Test-LinkError 'cyclic alias for aa' main.obj /opt:noref
New-TestExe main.obj '/opt:ref,icf'
Test-ExitCode 42

'int extra(void) { return 1; }' | Set-Content -Encoding ASCII extra.c
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:-flto=$mode" extra.c
    New-TestExe main.obj extra.obj /include:${prefix}extra '/opt:ref,icf'
    Test-ExitCode 42
}
