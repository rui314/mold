. "$PSScriptRoot/common.ps1"

# The debugger caches PDBs by GUID and age. Even a change that affects
# only the PDB must invalidate the GUID in the executable.
@'
struct Point { int x, y; };
int start(void) { struct Point p = {12, 30}; return p.x + p.y; }
'@ | New-TestObject point.c /Z7 /Zl /GS-

function New-DebugImage([string] $Label, [string] $SourceRoot, [int] $Threads) {
    @"
<AutoVisualizer xmlns="http://schemas.microsoft.com/vstudio/debugger/natvis/2010">
  <Type Name="Point"><DisplayString>$Label</DisplayString></Type>
</AutoVisualizer>
"@ | Set-Content -Encoding ASCII -LiteralPath point.natvis
    New-TestExe point.obj /debug /timestamp:0 /natvis:point.natvis `
        "/pdbsourcepath:$SourceRoot" "/threads:$Threads" | Out-Host
    if (!(Test-FileContains test.pdb $Label)) { throw 'missing NatVis file' }

    $exe = [IO.File]::ReadAllBytes('test.exe')
    $off = [Text.Encoding]::ASCII.GetString($exe).IndexOf('RSDS', [StringComparison]::Ordinal)
    if ($off -lt 0) { throw 'missing CodeView record' }
    return [Guid]::new([byte[]]$exe[($off + 4)..($off + 19)])
}

$first = New-DebugImage 'visual-one' 'C:\src' 1
Move-Item test.exe first.exe
Move-Item test.pdb first.pdb

$second = New-DebugImage 'visual-two' 'C:\src' 1
if ($first -eq $second) { throw 'NatVis changes must change the PDB GUID' }
$third = New-DebugImage 'visual-one' 'D:\src' 1
if ($first -eq $third) { throw 'source path changes must change the PDB GUID' }

# Changing just the COFF timestamp in the object leaves both outputs
# unchanged, even when linking with a different thread count.
$obj = [IO.File]::ReadAllBytes('point.obj')
$obj[4] = $obj[4] -bxor 1
[IO.File]::WriteAllBytes('point.obj', $obj)
New-DebugImage 'visual-one' 'C:\src' 4 | Out-Null
Invoke-TestTool fc.exe /b first.exe test.exe
Invoke-TestTool fc.exe /b first.pdb test.pdb
Test-ExitCode 42
