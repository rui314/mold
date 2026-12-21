. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# With RTTI the MS ABI vftable is an alias into a data object. Clang
# uses a largest COMDAT for it. Both IR files supply the same table.
@'
struct Base {
  virtual int number() { return 21; }
};
extern "C" int get(Base *);
'@ | Set-Content -Encoding Ascii shared.h
foreach ($side in 'left', 'right') {
    @"
#include "shared.h"
extern "C" int ${side}() {
  Base b;
  return get(&b);
}
"@ | Set-Content -Encoding Ascii "$side.cpp"
}
@'
#include "shared.h"
extern "C" int left();
extern "C" int right();
extern "C" int get(Base *p) { return p->number(); }
int main() { return left() + right(); }
'@ | New-TestObject main.cpp /MD /GR /O2

Invoke-TestTool clang.exe --driver-mode=cl /nologo /MD /GR /O2 /c /clang:-flto=full left.cpp right.cpp
Invoke-Mold /out:test.exe /subsystem:console '/opt:ref,noicf' main.obj left.obj right.obj
Test-ExitCode 42
