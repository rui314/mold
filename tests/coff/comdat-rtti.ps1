. "$PSScriptRoot/common.ps1"

# MSVC and clang-cl put an extra pointer just before the first virtual
# function when RTTI is enabled. A cast from another translation unit
# needs that pointer even on an object constructed without RTTI.
@'
struct Base { virtual int f() { return 1; } };
struct Derived : Base { int f() override { return 42; } };
Base *get();
'@ | Set-Content -Encoding ASCII shared.h

@'
#include "shared.h"
Derived object;
Base *get() { return &object; }
'@ | New-TestObject a.cpp /MD /GR-

@'
#include "shared.h"
Derived other;
int main() {
  Base *p = get();
  return dynamic_cast<Derived *>(p) ? p->f() : 0;
}
'@ | New-TestObject b.cpp /MD /GR

Invoke-Mold /out:test.exe a.obj b.obj
Test-ExitCode 42
Invoke-Mold /out:test.exe b.obj a.obj
Test-ExitCode 42
