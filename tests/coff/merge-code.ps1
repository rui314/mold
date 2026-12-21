. "$PSScriptRoot/common.ps1"

# Code padding must not overwrite zero-initialized data in the same
# output section. Check both BSS and reserved fields in the debug table.
@'
#include <windows.h>

extern IMAGE_DOS_HEADER __ImageBase;
volatile int x;

int start(void) {
  if (x) return 1;

  BYTE *base = (BYTE *)&__ImageBase;
  IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + __ImageBase.e_lfanew);
  DWORD rva = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_DEBUG].VirtualAddress;
  if (!rva) return 2;
  IMAGE_DEBUG_DIRECTORY *debug = (IMAGE_DEBUG_DIRECTORY *)(base + rva);
  if (debug->Characteristics) return 3;
  return 0;
}
'@ | New-TestObject a.c /GS- /Zl

New-TestExe /nodefaultlib /merge:.bss=.text /merge:.rdata=.text /cetcompat a.obj
Test-ExitCode 0
