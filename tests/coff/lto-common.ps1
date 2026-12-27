. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# A tentative definition in IR must still refer to the initializer in
# another object. Otherwise LLVM can fold the load to constant zero.
'int value; int start(void) { return value; }' | Set-Content -Encoding Ascii main.c
'int value = 42;' | New-TestObject init.c /GS- /Zl
Invoke-Mold /lib /out:init.lib init.obj

# Only a call produced by code generation selects this initializer.
@'
int value;
unsigned char buf[8192];
volatile unsigned length = sizeof(buf);
int start(void) {
  __builtin_memset(buf, 1, length);
  return value + buf[4097];
}
'@ | Set-Content -Encoding Ascii late.c
@'
int value = 41;
#include <stddef.h>
void *memset(void *dst, int ch, size_t count) {
  volatile unsigned char *p = dst;
  while (count--) *p++ = (unsigned char)ch;
  return dst;
}
'@ | Set-Content -Encoding Ascii rt.c

$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c', '/clang:-fno-builtin')
Invoke-TestTool clang.exe @flags rt.c
Invoke-Mold /lib /out:rt.lib rt.obj
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe @flags /clang:-fcommon "/clang:-flto=$mode" main.c late.c
    New-TestExe main.obj init.lib
    Test-ExitCode 0
    New-TestExe main.obj init.obj
    Test-ExitCode 42
    New-TestExe late.obj rt.lib
    Test-ExitCode 42

    $other = if ($mode -eq 'full') { 'thin' } else { 'full' }
    Invoke-TestTool clang.exe @flags "/clang:-flto=$other" /Foother.obj init.c
    New-TestExe main.obj other.obj
    Test-ExitCode 42
}
