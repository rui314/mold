. "$PSScriptRoot/common.ps1"

# The chain of calls runs backwards through the archive.
'int f0(void); int start(void) { return f0(); }' | New-TestObject main.c /Zl /GS-
$files = foreach ($i in 15..0) {
    $body = if ($i -eq 15) {
        'int f15(void) { return 27; }'
    } else {
        $next = $i + 1
        "int f$next(void); int f$i(void) { return f$next() + 1; }"
    }
    $body | New-TestObject "f$i.c" /Zl /GS- | Out-Host
    "f$i.obj"
}
Invoke-TestTool lib.exe /nologo /out:a.lib @files

New-TestExe main.obj a.lib /threads:1 /debug
Test-ExitCode 42
# Two links can finish in the same second. Check the default timestamp
# directly as well as comparing the files.
$image = [IO.File]::ReadAllBytes('test.exe')
$pe = [BitConverter]::ToInt32($image, 0x3c)
if ([BitConverter]::ToUInt32($image, $pe + 8) -ne 0) { throw 'unexpected PE timestamp' }
$exe = (Get-FileHash test.exe).Hash
$pdb = (Get-FileHash test.pdb).Hash
Remove-Item test.exe, test.pdb
New-TestExe main.obj a.lib /threads:4 /debug
Test-ExitCode 42
if ($exe -ne (Get-FileHash test.exe).Hash) { throw 'nondeterministic EXE' }
if ($pdb -ne (Get-FileHash test.pdb).Hash) { throw 'nondeterministic PDB' }
