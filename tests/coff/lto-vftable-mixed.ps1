. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# With /GR the vftable is an alias into the COMDAT with the RTTI
# locator. With /GR- it is an ordinary, smaller COMDAT. Keep the table
# with RTTI for both callers without recompiling the whole program.
@'
struct Base {
  virtual int number() { return 21; }
};
extern "C" int inspect(Base *);
'@ | Set-Content -Encoding Ascii shared.h
foreach ($side in 'left', 'right') {
    @"
#include "shared.h"
extern "C" int ${side}() { Base b; return inspect(&b); }
"@ | Set-Content -Encoding Ascii "$side.cpp"
}
@'
#include <typeinfo>
#include "shared.h"
extern "C" int left(), right();
extern "C" int inspect(Base *p) {
  return typeid(*p) == typeid(Base) ? p->number() : 0;
}
int main() { return left() + right(); }
'@ | New-TestObject main.cpp /MD /GR /O2

$flags = @('--driver-mode=cl', '/nologo', '/MD', '/O2', '/c', '/clang:-flto=thin')
Invoke-TestTool clang.exe @flags /GR- left.cpp
Invoke-TestTool clang.exe @flags /GR right.cpp
foreach ($objects in @('left.obj', 'right.obj'), @('right.obj', 'left.obj')) {
    $ErrorActionPreference = 'Continue'
    $log = & $env:mold /nologo /verbose /out:test.exe /subsystem:console '/opt:ref,noicf' main.obj @objects 2>&1 | Out-String
    $status = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($status -ne 0) { throw $log }
    if ([regex]::Matches($log, 'LTO: 0 full, 2 thin modules').Count -ne 1) { throw $log }
    Test-ExitCode 42
}
