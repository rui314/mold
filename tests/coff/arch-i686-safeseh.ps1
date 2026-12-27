. "$PSScriptRoot/common.ps1"

# Exercise the loader's handler validation as well as inspecting the
# relocated table supplied by the CRT.
@'
#include <windows.h>
extern IMAGE_DOS_HEADER __ImageBase;
int main(void) {
    BYTE *base = (BYTE *)&__ImageBase;
    IMAGE_NT_HEADERS *nt = (IMAGE_NT_HEADERS *)(base + __ImageBase.e_lfanew);
    DWORD rva = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG].VirtualAddress;
    if (!rva) return 1;
    IMAGE_LOAD_CONFIG_DIRECTORY *cfg = (IMAGE_LOAD_CONFIG_DIRECTORY *)(base + rva);
    DWORD *handlers = (DWORD *)cfg->SEHandlerTable;
    if (!!handlers != !!cfg->SEHandlerCount) return 2;
    for (DWORD i = 0; i < cfg->SEHandlerCount; ++i) {
        if (!handlers[i] || handlers[i] >= nt->OptionalHeader.SizeOfImage) return 3;
        if (i && handlers[i - 1] >= handlers[i]) return 4;
    }
    __try {
        RaiseException(42, 0, 0, NULL);
    } __except (GetExceptionCode() == 42 ? EXCEPTION_EXECUTE_HANDLER : EXCEPTION_CONTINUE_SEARCH) {
        return handlers ? 42 : 43;
    }
    return 5;
}
'@ | New-TestObject main.c /MT /O2 /Gy
Invoke-Mold /out:test.exe main.obj kernel32.lib
Test-ExitCode 42
Invoke-Mold /out:test.exe /safeseh /opt:ref main.obj kernel32.lib
Test-ExitCode 42
Invoke-Mold /out:test.exe /safeseh:no main.obj kernel32.lib
Test-ExitCode 43

# An object without @feat.00 suppresses the table unless /safeseh
# explicitly requires every object to be compatible.
Skip-IfToolMissing clang.exe
'.text', '.globl _other', '_other: ret' | Set-Content -Encoding ASCII other.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c other.s -o other.obj
Invoke-Mold /out:test.exe main.obj other.obj kernel32.lib
Test-ExitCode 43
Test-LinkError 'other.obj.*not compatible with /safeseh' /entry:other /safeseh other.obj
