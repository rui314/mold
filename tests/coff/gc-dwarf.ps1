. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Clang emits references to both functions in .debug_info, .debug_line
# and .debug_ranges. Only the program's own references count for GC.
@'
const char *unused(void) { return "dead-dwarf-data"; }
int start(void) { return 42; }
'@ | Set-Content -Encoding ASCII main.c
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -O2 -ffunction-sections -fdata-sections -gdwarf-4 -c main.c -o main.obj

New-TestExe main.obj /opt:ref /debug:nodwarf
Test-ExitCode 42
if (Test-FileContains test.exe dead-dwarf-data) { throw 'DWARF kept unused code alive' }
if (Test-FileContains test.exe '.debug_') { throw 'unexpected DWARF section' }
