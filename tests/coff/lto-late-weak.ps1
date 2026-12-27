. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# Only code generation turns this intrinsic into a call to memset.
# Extracting its object must not make its weak hook override the
# ordinary definition in the original bitcode.
@'
unsigned char buf[8192];
volatile unsigned length = sizeof(buf);
extern volatile int seen;
int hook(void) { return 41; }
int start(void) {
  __builtin_memset(buf, 1, length);
  return buf[4097] + seen;
}
'@ | Set-Content -Encoding Ascii main.c
@'
extern volatile int seen;
__attribute__((weak)) int hook(void) { return 5; }
#include <stddef.h>
void *memset(void *dst, int ch, size_t n) {
  volatile unsigned char *p = dst;
  while (n--) *p++ = (unsigned char)ch;
  seen = hook();
  return dst;
}
'@ | Set-Content -Encoding Ascii rt.c
'volatile int seen;' | New-TestObject state.c /Zl /GS-
$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c', '/clang:-fno-builtin')
Invoke-TestTool clang.exe @flags rt.c
Invoke-Mold /lib /out:runtime.lib rt.obj
foreach ($mode in 'none', 'full', 'thin') {
    $arg = if ($mode -eq 'none') { '/clang:-fno-lto' } else { "/clang:-flto=$mode" }
    Invoke-TestTool clang.exe @flags $arg main.c
    New-TestExe main.obj state.obj rt.obj
    Test-ExitCode 42
    New-TestExe main.obj state.obj runtime.lib
    Test-ExitCode 42
}
