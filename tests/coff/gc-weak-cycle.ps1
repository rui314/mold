. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Put two weak aliases in different GC batches. Only relocations refer
# to them, so archive extraction cannot diagnose either cycle.
@"
.text
.globl ${prefix}start
${prefix}start:
.rept 1024
    $ptr ${prefix}start
.endr
    $ptr aa
.irp n,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16
.section .pad\n,"dr"
    .long 0
.endr
.section .last,"dr"
    $ptr cc
.weak aa
.weak cc
"@ | Set-Content -Encoding ASCII main.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c main.s -o main.obj

# Assemblers reject cyclic aliases. Point each weak external's
# auxiliary record back to its own COFF symbol index.
$data = [IO.File]::ReadAllBytes('main.obj')
foreach ($weak in (Get-WeakExternal $data)) {
    [BitConverter]::GetBytes($weak.Index).CopyTo($data, $weak.Aux)
}
[IO.File]::WriteAllBytes('main.obj', $data)

foreach ($opt in '/opt:ref', '/opt:noref') {
    $log = Test-LinkError 'cyclic alias for aa' main.obj $opt /threads:4
    if ($log -match 'cyclic alias for cc') { throw 'diagnosed both alias cycles' }
}
