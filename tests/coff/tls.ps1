. "$PSScriptRoot/common.ps1"

@'
#include <windows.h>

__declspec(thread) int value = 12;
DWORD WINAPI worker(LPVOID p) { return value++; }

int main(void) {
  value = 30;
  HANDLE t = CreateThread(0, 0, worker, 0, 0, 0);
  if (!t || WaitForSingleObject(t, 5000) != WAIT_OBJECT_0) return 1;
  DWORD code;
  if (!GetExitCodeThread(t, &code)) return 2;
  CloseHandle(t);
  return value + code;
}
'@ | New-TestObject main.c /MD

Invoke-Mold /out:test.exe main.obj kernel32.lib
Test-ExitCode 42
