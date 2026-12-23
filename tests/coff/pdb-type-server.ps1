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
Move-Item test.exe first.exe
Move-Item test.pdb first.pdb

Move-Item build\types.pdb package
'incomplete' | Set-Content -Encoding ASCII build\types.pdb
New-TestExe package\sample.lib /debug:full /wx
Invoke-TestTool fc.exe /b first.pdb test.pdb
