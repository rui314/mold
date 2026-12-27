. "$PSScriptRoot/common.ps1"

# The only delayed call is dead. The delay helper and its own
# dependencies must be collectible along with the import.
@'
__declspec(dllimport) int __stdcall MessageBeep(unsigned);
__declspec(dllimport) unsigned __stdcall GetLastError(void);
void *__stdcall __delayLoadHelper2(void *desc, void *slot) {
  GetLastError();
  return 0;
}
int unused(void) { return MessageBeep(0); }
int start(void) { return 42; }
'@ | New-TestObject main.c /Zl /GS- /Gy

New-TestExe main.obj user32.lib /delayload:user32.dll /opt:ref
Test-ExitCode 42
if (Test-FileContains test.exe MessageBeep) { throw 'retained a dead delayed import' }
if (Test-FileContains test.exe GetLastError) { throw 'retained the delay helper' }
