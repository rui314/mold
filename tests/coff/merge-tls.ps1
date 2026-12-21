. "$PSScriptRoot/common.ps1"

# TLS accesses use section-relative relocations. Ordinary data before
# the TLS template would shift every thread's variable offsets.
@'
#include <windows.h>

volatile int ordinary = 4;
__declspec(thread) __declspec(align(64)) volatile int value = 17;
__declspec(thread) DWORD notification;
thread_local DWORD owner = GetCurrentThreadId();

void NTAPI callback(PVOID, DWORD reason, PVOID) { notification = reason; }

#pragma const_seg(".CRT$XLB")
extern "C" const PIMAGE_TLS_CALLBACK hook = callback;
#pragma const_seg()
#pragma comment(linker, "/include:hook")

bool check(DWORD reason) {
  volatile UINT_PTR addr = (UINT_PTR)&value;
  return addr % 64 == 0 && notification == reason &&
         owner == GetCurrentThreadId() && value == 17;
}

DWORD WINAPI worker(void *) {
  if (!check(DLL_THREAD_ATTACH)) return 1;
  ++ordinary;
  return value++;
}

int main() {
  if (!check(DLL_PROCESS_ATTACH)) return 2;
  value = 20;
  HANDLE t = CreateThread(nullptr, 0, worker, nullptr, 0, nullptr);
  if (!t || WaitForSingleObject(t, 5000) != WAIT_OBJECT_0) return 3;
  DWORD code;
  if (!GetExitCodeThread(t, &code)) return 4;
  CloseHandle(t);
  return ordinary + value + code;
}
'@ | New-TestObject main.cpp /MD /EHsc /O2 /Gy /Gw

foreach ($section in '.data', '.rdata') {
    Invoke-Mold /out:test.exe main.obj kernel32.lib "/merge:.tls=$section" "/merge:.pdata=$section"
    Test-ExitCode 42
}
