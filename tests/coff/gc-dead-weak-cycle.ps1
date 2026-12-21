. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Only a discarded COMDAT refers to the cycle. Neither ICF's address
# significance scan nor LTO's symbol preservation pass should follow it.
@'
.text
.globl start
start:
    movl $42, %eax
    ret
.section .text$dead,"xr",discard,dead
.globl dead
dead:
    .quad aa
.weak aa
'@ | Set-Content -Encoding ASCII main.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c main.s -o main.obj

# The assembler rejects cycles. Make the weak external point to itself.
$data = [IO.File]::ReadAllBytes('main.obj')
$symbols = [BitConverter]::ToInt32($data, 8)
$count = [BitConverter]::ToInt32($data, 12)
for ($i = 0; $i -lt $count; $i++) {
    $pos = $symbols + 18 * $i
    if ($data[$pos + 16] -eq 105) {
        [BitConverter]::GetBytes([int]$i).CopyTo($data, $pos + 18)
    }
    $i += $data[$pos + 17]
}
[IO.File]::WriteAllBytes('main.obj', $data)

Test-LinkError 'cyclic alias for aa' main.obj /opt:noref
New-TestExe main.obj '/opt:ref,icf'
Test-ExitCode 42

'int extra(void) { return 1; }' | Set-Content -Encoding ASCII extra.c
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:-flto=$mode" extra.c
    New-TestExe main.obj extra.obj /include:extra '/opt:ref,icf'
    Test-ExitCode 42
}
