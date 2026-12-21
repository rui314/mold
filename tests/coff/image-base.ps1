. "$PSScriptRoot/common.ps1"

# __ImageBase normally points to the DOS header. An input definition
# overrides the linker's default, even if it is a common symbol.
'extern volatile unsigned char __ImageBase; int start(void) { return __ImageBase; }' |
    New-TestObject main.c /Zl /GS-
New-TestExe main.obj
Test-ExitCode 77

'unsigned char __ImageBase = 42;' | New-TestObject value.c /Zl /GS-
New-TestExe main.obj value.obj
Test-ExitCode 42

'unsigned char __ImageBase;' | New-TestObject zero.c /Zl /GS-
New-TestExe main.obj zero.obj
Test-ExitCode 0
