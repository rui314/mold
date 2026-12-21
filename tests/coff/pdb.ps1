. "$PSScriptRoot/common.ps1"

@'
struct Point { int x, y; };
int sum(struct Point *p) { return p->x + p->y; }
int start(void) { struct Point p = { 12, 30 }; return sum(&p); }
'@ | New-TestObject sample.c /Z7 /Zl /GS-

New-TestExe sample.obj /debug:full /pdb:sample.pdb
Test-ExitCode 42

# The CodeView directory in the executable must name this PDB and
# identify it with the same 16-byte GUID as the PDB info stream.
$exe = [IO.File]::ReadAllBytes('test.exe')
$off = [Text.Encoding]::ASCII.GetString($exe).IndexOf('RSDS', [StringComparison]::Ordinal)
if ($off -lt 0 -or !(Test-FileContains test.exe sample.pdb)) { throw 'no PDB reference' }
$guid = [Guid]::new([byte[]]$exe[($off + 4)..($off + 19)])
if (!(Test-FileContains sample.pdb 'Microsoft C/C++ MSF 7.00')) { throw 'bad PDB header' }

if (Get-Command llvm-pdbutil.exe -ErrorAction SilentlyContinue) {
    $dump = Invoke-TestTool llvm-pdbutil.exe dump -summary -modules -publics -symbols -types -l sample.pdb |
        Out-String
    foreach ($text in "$guid", 'sample.obj', 'sample.c', 'S_PUB32', 'S_GPROC32', 'sum',
                      'LF_STRUCTURE', 'Point', 'line/addr entries') {
        if ($dump -notmatch [regex]::Escape($text)) { throw "PDB dump missing $text" }
    }
}
