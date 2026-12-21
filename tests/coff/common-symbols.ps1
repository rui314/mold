. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Use assembly to specify both the order and size of the common symbols.
# The larger definition of array wins and the initialized definition of
# value overrides the common symbol.
@'
.comm zebra,4,2
.comm apple,4,2
.comm array,4,2
.comm value,4,2
'@ | Set-Content -Encoding ASCII a.s
@'
.comm later,4,2
.comm array,32,5
'@ | Set-Content -Encoding ASCII b.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c a.s -o a.obj
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c b.s -o b.obj

@'
#include <stdint.h>
extern int zebra, apple, later, array[8];
int value = 42;
int start(void) {
  if (zebra || apple || later || array[7])
    return 1;
  if ((uintptr_t)&zebra >= (uintptr_t)&apple || (uintptr_t)&apple >= (uintptr_t)&later)
    return 2;
  if ((uintptr_t)array <= (uintptr_t)&later || (uintptr_t)array % 32)
    return 3;
  array[7] = value;
  return array[7];
}
'@ | New-TestObject main.c /Zl /GS-

New-TestExe a.obj b.obj main.obj /opt:ref /debug /threads:1
Test-ExitCode 42
$hash = (Get-FileHash test.exe, test.pdb).Hash -join ' '
Remove-Item test.exe, test.pdb
New-TestExe a.obj b.obj main.obj /opt:ref /debug /threads:8
Test-ExitCode 42
if (((Get-FileHash test.exe, test.pdb).Hash -join ' ') -ne $hash) {
    throw 'common symbol layout changed with the number of workers'
}
