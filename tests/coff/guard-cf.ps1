. "$PSScriptRoot/common.ps1"

# The loader consumes a sorted table of valid indirect call targets.
# Check its contents after relocation as well as making a guarded call.
@'
#include <windows.h>

extern IMAGE_DOS_HEADER __ImageBase;
__declspec(noinline) int answer(void) { return 42; }
int (*volatile call)(void) = answer;

int main(void) {
  BYTE *base = (BYTE *)&__ImageBase;
  IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + __ImageBase.e_lfanew);
  IMAGE_OPTIONAL_HEADER *hdr = &nt->OptionalHeader;
  if (!(hdr->DllCharacteristics & IMAGE_DLLCHARACTERISTICS_GUARD_CF)) return 1;

  DWORD rva = hdr->DataDirectory[IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG].VirtualAddress;
  if (!rva) return 2;
  IMAGE_LOAD_CONFIG_DIRECTORY *cfg = (IMAGE_LOAD_CONFIG_DIRECTORY *)(base + rva);
  if (!(cfg->GuardFlags & IMAGE_GUARD_CF_INSTRUMENTED)) return 3;
  if (!(cfg->GuardFlags & IMAGE_GUARD_CF_FUNCTION_TABLE_PRESENT)) return 4;

  DWORD *table = (DWORD *)cfg->GuardCFFunctionTable;
  int found = 0;
  for (size_t i = 0; i < cfg->GuardCFFunctionCount; ++i) {
    if (i && table[i - 1] >= table[i]) return 5;
    if (base + table[i] == (BYTE *)answer) found = 1;
  }
  return found ? call() : 6;
}
'@ | New-TestObject main.c /MD /O2 /Gy /guard:cf

Invoke-Mold /guard:cf '/opt:ref,icf' /out:test.exe main.obj
Test-ExitCode 42
