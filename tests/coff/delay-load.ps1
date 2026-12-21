. "$PSScriptRoot/common.ps1"

# The delay-load thunk must preserve both integer and vector argument
# registers across its first call to the loader.
@'
__declspec(dllexport) double add(int a, double b, int c, double d) {
  return a + b + c + d;
}
'@ | New-TestObject add.c /MD

Invoke-Mold /out:delayed.dll /dll add.obj

@'
#include <windows.h>
#include <delayimp.h>

__declspec(dllimport) double add(int, double, int, double);

int main(void) {
  if (GetModuleHandleA("delayed.dll")) return 1;
  if (add(4, 9.5, 8, 20.5) != 42) return 2;
  if (!GetModuleHandleA("delayed.dll")) return 3;
  if (!__FUnloadDelayLoadedDLL2("delayed.dll")) return 4;
  if (GetModuleHandleA("delayed.dll")) return 5;
  return add(10, 5.25, 18, 8.75) == 42 ? 0 : 6;
}
'@ | New-TestObject main.c /MD

Invoke-Mold /out:test.exe main.obj delayed.lib delayimp.lib kernel32.lib `
    /delayload:delayed.dll /delay:unload
Test-ExitCode 0
