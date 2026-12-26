. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The two objects describe the same type. Only one has precomputed
# hashes, so merging their types exercises both paths in one link.
@'
struct Point { int x, y; };
int sum(struct Point *p) { return p->x + p->y; }
'@ | Set-Content -Encoding ASCII sum.c
@'
struct Point { int x, y; };
int sum(struct Point *);
int start(void) { struct Point p = {12, 30}; return sum(&p); }
'@ | Set-Content -Encoding ASCII main.c

Invoke-TestTool clang.exe --driver-mode=cl /nologo /c /Z7 /Zl /GS- /clang:-gcodeview-ghash sum.c
Invoke-TestTool clang.exe --driver-mode=cl /nologo /c /Z7 /Zl /GS- main.c
if (!(Test-FileContains sum.obj '.debug$H')) { throw 'missing .debug$H' }

New-TestExe /debug:ghash /timestamp:0 sum.obj main.obj
Test-ExitCode 42
Move-Item test.pdb first.pdb
New-TestExe /debug:noghash /timestamp:0 sum.obj main.obj
Invoke-TestTool fc.exe /b first.pdb test.pdb
