. "$PSScriptRoot/common.ps1"

# Leave room below the last explicitly assigned ordinal and fill the
# free slots in name order. All three names are also visible at runtime.
@'
int alpha(void) { return 10; }
int beta(void) { return 12; }
int last(void) { return 20; }
'@ | New-TestObject numbers.c /Zl /GS-
Invoke-Mold /dll /noentry /out:numbers.dll /export:beta '/export:last,@65535' /export:alpha numbers.obj

@'
#include <windows.h>
__declspec(dllimport) int last(void);
typedef int (*Func)(void);
int start(void) {
  HMODULE dll = GetModuleHandleA("numbers.dll");
  Func a = (Func)GetProcAddress(dll, MAKEINTRESOURCEA(65533));
  Func b = (Func)GetProcAddress(dll, MAKEINTRESOURCEA(65534));
  if (!a || !b) return 1;
  if (a != (Func)GetProcAddress(dll, "alpha")) return 2;
  if (b != (Func)GetProcAddress(dll, "beta")) return 3;
  if (last != (Func)GetProcAddress(dll, "last")) return 4;
  return a() + b() + last();
}
'@ | New-TestObject main.c /Zl /GS-
New-TestExe main.obj numbers.lib
Test-ExitCode 42
