. "$PSScriptRoot/common.ps1"

# The original compiler PDB path is embedded in both objects. After a
# move, a new build can leave a partial file there. The matching PDB
# next to the library must still supply all the types.
New-Item -ItemType Directory build, package | Out-Null
@'
struct Pair { int a, b; };
int sum(struct Pair *p) { return p->a + p->b; }
'@ | New-TestObject sum.c /Zl /GS- /Zi /Fdbuild\types.pdb
@'
struct Pair { int a, b; };
int sum(struct Pair *);
int start(void) { struct Pair p = { 12, 30 }; return sum(&p); }
'@ | New-TestObject main.c /Zl /GS- /Zi /Fdbuild\types.pdb
Invoke-TestTool lib.exe /nologo /out:package\sample.lib main.obj sum.obj

New-TestExe package\sample.lib /debug:full /wx
Test-ExitCode 42
$pdb = (Get-FileHash test.pdb).Hash
Remove-Item test.exe, test.pdb
Move-Item build\types.pdb package
'incomplete' | Set-Content -Encoding ASCII build\types.pdb
New-TestExe package\sample.lib /debug:full /wx
if ((Get-FileHash test.pdb).Hash -ne $pdb) { throw 'failed to use the PDB next to the library' }
