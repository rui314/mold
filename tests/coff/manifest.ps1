. "$PSScriptRoot/common.ps1"

Set-Content -Encoding ASCII -Path a.rc -Value '17 RCDATA BEGIN 42, 62000 END'
Invoke-TestTool rc.exe /fo a.res a.rc

@'
#include <windows.h>

int start(void) {
  if (!FindResourceA(0, MAKEINTRESOURCEA(1), RT_MANIFEST)) return 1;
  HRSRC res = FindResourceA(0, MAKEINTRESOURCEA(17), RT_RCDATA);
  if (!res || SizeofResource(0, res) != 4) return 2;
  const WORD *data = (const WORD *)LockResource(LoadResource(0, res));
  return data && data[1] == 62000 ? data[0] : 3;
}
'@ | New-TestObject main.c /Zl /GS-

New-TestExe main.obj a.res /manifest:embed
Test-ExitCode 42
