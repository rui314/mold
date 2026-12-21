. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Put two weak aliases in different GC batches. Only relocations refer
# to them, so archive extraction cannot diagnose either cycle.
@'
.text
.globl start
start:
.rept 1024
    .quad start
.endr
    .quad aa
.irp n,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16
.section .pad\n,"dr"
    .long 0
.endr
.section .last,"dr"
    .quad cc
.weak aa
.weak cc
'@ | Set-Content -Encoding ASCII main.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c main.s -o main.obj

# Assemblers reject cyclic aliases. Point each weak external's
# auxiliary record back to its own COFF symbol index.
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

foreach ($opt in '/opt:ref', '/opt:noref') {
    $log = Test-LinkError 'cyclic alias for aa' main.obj $opt /threads:4
    if ($log -match 'cyclic alias for cc') { throw 'diagnosed both alias cycles' }
}
