. "$PSScriptRoot/common.ps1"

# The Visual C++ libraries ship several unrelated PDBs with the same
# all-ones GUID. Make the object and compiler PDB agree on that GUID.
function Set-SharedGuid([string] $Name) {
    $obj = [IO.File]::ReadAllBytes("$Name.obj")
    $pdb = [IO.File]::ReadAllBytes("build\$Name.pdb")
    $bytes = [Text.Encoding]::GetEncoding(28591)
    $header = $bytes.GetString($obj).IndexOf('.debug$T', [StringComparison]::Ordinal)
    if ($header -lt 0) { throw 'missing type section' }
    $pos = [BitConverter]::ToInt32($obj, $header + 20)
    if ([BitConverter]::ToUInt16($obj, $pos + 6) -ne 0x1515) { throw 'missing LF_TYPESERVER2' }
    $guid = $bytes.GetString($obj, $pos + 8, 16)
    for ($i = 0; $i -lt 16; $i++) {
        $obj[$pos + 8 + $i] = 255
    }
    # A compiler PDB can contain an older copy of its info stream.
    $data = $bytes.GetString($pdb)
    $off = $data.IndexOf($guid, [StringComparison]::Ordinal)
    if ($off -lt 0) { throw 'missing PDB GUID' }
    while ($off -ge 0) {
        for ($i = 0; $i -lt 16; $i++) { $pdb[$off + $i] = 255 }
        $off = $data.IndexOf($guid, $off + 16, [StringComparison]::Ordinal)
    }
    [IO.File]::WriteAllBytes("$Name.obj", $obj)
    [IO.File]::WriteAllBytes("$Name.pdb", $pdb)
}

function Test-Types {
    foreach ($field in 'first_field', 'second_field') {
        if (!(Test-FileContains "$PWD\test.pdb" $field)) { throw "missing field $field" }
    }
}

New-Item -ItemType Directory build | Out-Null
@'
struct First { int first_field; } x = {12};
int f(void);
int start(void) { return x.first_field + f(); }
'@ | New-TestObject a.c /Zl /GS- /Zi /Fdbuild\a.pdb
@'
struct Second { int second_field; } y = {30};
int f(void) { return y.second_field; }
'@ | New-TestObject b.c /Zl /GS- /Zi /Fdbuild\b.pdb
Set-SharedGuid a
Set-SharedGuid b
New-TestExe /debug /wx /repro a.obj b.obj
Test-Types
Invoke-TestTool tar.exe -xf test.exe.repro.tar
Remove-Item a.obj, b.obj, a.pdb, b.pdb, startup.obj

Set-Location test.exe.repro
Invoke-Mold '@response.txt'
Test-Types
Test-ExitCode 42
