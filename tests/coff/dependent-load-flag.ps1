. "$PSScriptRoot/common.ps1"

@'
#include <windows.h>
extern const IMAGE_LOAD_CONFIG_DIRECTORY _load_config_used;

int main(void) {
  return _load_config_used.DependentLoadFlags == LOAD_LIBRARY_SEARCH_SYSTEM32 ? 42 : 1;
}
'@ | New-TestObject main.c /MT

Invoke-Mold /dependentloadflag:0x800 /out:test.exe main.obj
Test-ExitCode 42
