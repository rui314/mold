. "$PSScriptRoot/common.ps1"

# Ask the Windows symbol engine to resolve a function address in the
# running executable to a name and source line in its own PDB.
@'
#include <windows.h>
#include <dbghelp.h>
#include <string.h>
#pragma comment(lib, "dbghelp.lib")
__declspec(noinline) int answer(void) { return 42; }
int main(void) {
    HANDLE p = GetCurrentProcess();
    SymSetOptions(SYMOPT_LOAD_LINES | SYMOPT_FAIL_CRITICAL_ERRORS);
    if (!SymInitialize(p, ".", FALSE)) return 1;
    DWORD64 base = (DWORD64)GetModuleHandleW(NULL);
    if (!SymLoadModuleEx(p, 0, "test.exe", 0, base, 0, 0, 0)) return 2;
    char buf[sizeof(SYMBOL_INFO) + MAX_SYM_NAME] = {0};
    SYMBOL_INFO *sym = (SYMBOL_INFO *)buf;
    sym->SizeOfStruct = sizeof(SYMBOL_INFO);
    sym->MaxNameLen = MAX_SYM_NAME;
    if (!SymFromAddr(p, (DWORD64)&answer, 0, sym)) return 3;
    if (strcmp(sym->Name, "answer")) return 4;
    IMAGEHLP_LINE64 line = { sizeof(IMAGEHLP_LINE64) };
    DWORD disp;
    if (!SymGetLineFromAddr64(p, (DWORD64)&answer, &disp, &line)) return 5;
    if (!line.LineNumber || !strstr(line.FileName, "debugger.c")) return 6;
    SymCleanup(p);
    return answer();
}
'@ | New-TestObject debugger.c /Zi /Fdtypes.pdb /MD /GS-

Invoke-Mold /out:test.exe debugger.obj kernel32.lib /debug:full /incremental:no /pdb:test.pdb
Test-ExitCode 42
