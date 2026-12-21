. "$PSScriptRoot/common.ps1"

# With /Z7 and /Yu, the compiler puts the first part of the type
# stream in the /Yc object. The consumer can precede it on the command line.
@'
struct Coordinate { int x, y; };
int sum(Coordinate p);
'@ | Set-Content -Encoding ASCII coord.h

@'
#include "coord.h"
int sum(Coordinate p) { return p.x + p.y; }
'@ | New-TestObject header.cpp /Yccoord.h /Fpcoord.pch /Z7 /MD

@'
#include "coord.h"
struct Position { Coordinate point; };
int main() {
  Position pos = {{12, 30}};
  return sum(pos.point);
}
'@ | New-TestObject main.cpp /Yucoord.h /Fpcoord.pch /Z7 /MD

Invoke-Mold /out:test.exe /debug /wx main.obj header.obj
Test-ExitCode 42
if (Get-Command llvm-pdbutil.exe -ErrorAction SilentlyContinue) {
    $types = Invoke-TestTool llvm-pdbutil.exe dump -types test.pdb | Out-String
    foreach ($name in 'Coordinate', 'Position', 'point') {
        if (!$types.Contains($name)) { throw "missing $name in precompiled types" }
    }
}
