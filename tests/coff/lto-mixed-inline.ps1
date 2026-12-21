. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Each optimizer sees its own definitions. The program still has just
# one inline object and one function-local static, including their guards.
@'
extern "C" int init();
struct Counter {
  int value;
  Counter() : value(init()) {}
};
inline Counter instance;
inline int &local_counter() {
  static int value = init();
  return value;
}
'@ | Set-Content -Encoding Ascii counter.h
foreach ($side in 'left', 'right') {
    @"
#include "counter.h"
extern "C" int ${side}() { return ++instance.value + ++local_counter(); }
extern "C" int *${side}_global() { return &instance.value; }
extern "C" int *${side}_local() { return &local_counter(); }
"@ | Set-Content -Encoding Ascii "$side.cpp"
}
@'
static int calls;
int init(void) { return ++calls; }
int left(void), right(void);
int *left_global(void), *right_global(void), *left_local(void), *right_local(void);
int main(void) {
  int a = left();
  int b = right();
  if (calls != 2) return 100 + calls;
  if (a != 5 || b != 7) return 11;
  if (left_global() != right_global()) return 12;
  if (left_local() != right_local()) return 13;
  return 42;
}
'@ | New-TestObject main.c /MD

$flags = @('--driver-mode=cl', '/nologo', '/MD', '/O2', '/c', '/std:c++17')
foreach ($mode in 'full', 'thin') {
    $other = if ($mode -eq 'full') { 'thin' } else { 'full' }
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" left.cpp
    Invoke-TestTool clang.exe @flags "/clang:-flto=$other" right.cpp
    Invoke-Mold /lib /out:right.lib right.obj
    Invoke-Mold /out:test.exe /subsystem:console '/opt:ref,noicf' main.obj left.obj right.lib
    Test-ExitCode 42
}
