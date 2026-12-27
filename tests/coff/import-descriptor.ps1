. "$PSScriptRoot/common.ps1"

# A client can name the descriptor and the terminators supplied by a
# Microsoft import library. The addresses must refer to the loader's
# actual tables, including when the DLL has no live imports.
'__declspec(dllexport) int answer(void) { return 42; }' | New-TestObject dll.c /Zl /GS-
Invoke-Mold /dll /noentry /out:provider.dll dll.obj

@"
#include <windows.h>
#include <string.h>

extern IMAGE_DOS_HEADER __ImageBase;
#ifdef _M_IX86
#define __IMPORT_DESCRIPTOR_provider _IMPORT_DESCRIPTOR_provider
#define __NULL_IMPORT_DESCRIPTOR _NULL_IMPORT_DESCRIPTOR
#endif
extern IMAGE_IMPORT_DESCRIPTOR __IMPORT_DESCRIPTOR_provider;
extern IMAGE_IMPORT_DESCRIPTOR __NULL_IMPORT_DESCRIPTOR;
extern ULONG_PTR last;
extern ULONG_PTR ${imp}answer;

int main(void) {
  BYTE *base = (BYTE *)&__ImageBase;
  IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + __ImageBase.e_lfanew);
  IMAGE_DATA_DIRECTORY dir = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
  IMAGE_IMPORT_DESCRIPTOR *desc = &__IMPORT_DESCRIPTOR_provider;
  BYTE *end = base + dir.VirtualAddress + dir.Size;
  if ((BYTE *)desc < base + dir.VirtualAddress || (BYTE *)desc >= end) return 1;
  if ((BYTE *)(&__NULL_IMPORT_DESCRIPTOR + 1) != end) return 2;
  if (__NULL_IMPORT_DESCRIPTOR.Name || last) return 3;
  if (strcmp((char *)(base + desc->Name), "provider.dll")) return 4;
  ULONG_PTR *iat = (ULONG_PTR *)(base + desc->FirstThunk);
#ifdef IMPORT
  if (iat != &${imp}answer || iat + 1 != &last) return 5;
  return ((int (*)(void))iat[0])();
#else
  if (iat != &last || GetModuleHandleA("provider.dll")) return 6;
  return 42;
#endif
}
"@ | Set-Content -Encoding ASCII main.c

# The IAT terminator's symbol name starts with the DEL character.
$alias = "/alternatename:${prefix}last=$([char]127)provider_NULL_THUNK_DATA"
foreach ($flag in '/UIMPORT', '/DIMPORT') {
    Invoke-TestTool cl.exe /nologo /c /MD $flag main.c
    Invoke-Mold /out:test.exe main.obj provider.lib kernel32.lib $alias
    Test-ExitCode 42
}
