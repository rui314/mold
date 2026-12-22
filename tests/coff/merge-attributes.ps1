. "$PSScriptRoot/common.ps1"

# Merge writable sections that sort before and after the destination.
# Only the destination's permissions and its /section override apply.
@'
#include <windows.h>

extern IMAGE_DOS_HEADER __ImageBase;
#pragma section(".alpha", read, write)
#pragma section(".middle", read)
#pragma section(".omega", read, write)
__declspec(allocate(".alpha")) int a = 1;
__declspec(allocate(".middle")) const int b = 2;
__declspec(allocate(".omega")) int c = 3;

int start(void) {
  BYTE *base = (BYTE *)&__ImageBase;
  IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + __ImageBase.e_lfanew);
  IMAGE_SECTION_HEADER *s = IMAGE_FIRST_SECTION(nt);
  for (int i = 0; i < nt->FileHeader.NumberOfSections; ++i, ++s) {
    UINT_PTR begin = (UINT_PTR)base + s->VirtualAddress;
    DWORD size = s->Misc.VirtualSize;
    if ((UINT_PTR)&a - begin >= size || (UINT_PTR)&b - begin >= size ||
        (UINT_PTR)&c - begin >= size)
      continue;
    DWORD flags = s->Characteristics;
    if ((flags & IMAGE_SCN_CNT_CODE) && (flags & IMAGE_SCN_CNT_INITIALIZED_DATA))
      return 4;
    return !!(flags & IMAGE_SCN_MEM_WRITE) + 2 * !!(flags & IMAGE_SCN_MEM_EXECUTE);
  }
  return 5;
}
'@ | New-TestObject main.c /GS- /Zl

$objects = @('main.obj', '/merge:.alpha=.middle', '/merge:.omega=.middle')
New-TestExe @objects
Test-ExitCode 0
New-TestExe @objects '/section:.middle,RW'
Test-ExitCode 1
New-TestExe @objects /merge:.middle=.text
Test-ExitCode 2

# Directives in objects follow the command line. The first /merge
# selects the destination and the last /section sets its permissions.
@'
#pragma comment(linker, "/merge:.alpha=.other")
#pragma comment(linker, "/section:.middle,R")
'@ | New-TestObject overrides.c /Zl
New-TestExe @objects '/section:.middle,RW' overrides.obj
Test-ExitCode 0
