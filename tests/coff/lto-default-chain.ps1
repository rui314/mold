. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Only the generated call to memset selects rt.obj. Its /defaultlib
# chain contributes more bitcode before we repeat LTO.
@'
unsigned char buf[8192];
volatile unsigned length = sizeof(buf);
volatile int calls;
void note(void) { ++calls; }
int start(void) {
  __builtin_memset(buf, 41, length);
  return buf[4097] + calls;
}
'@ | Set-Content -Encoding Ascii main.c
@'
#pragma comment(linker, "/defaultlib:first.obj")
int dispatch(void);
void note(void);
void *memset(void *dst, int ch, unsigned long long count) {
  volatile unsigned char *p = dst;
  while (count--) *p++ = (unsigned char)ch;
  if (dispatch() == 42) note();
  return dst;
}
'@ | Set-Content -Encoding Ascii rt.c
@'
#pragma comment(linker, "/defaultlib:second.obj")
int first(void) { return 1; }
'@ | Set-Content -Encoding Ascii first.c
@'
#pragma comment(linker, "/defaultlib:first.obj")
#pragma comment(lib, "answer.lib")
int second(void) { return 2; }
'@ | Set-Content -Encoding Ascii second.c
'int dispatch(void) { return 42; }' | Set-Content -Encoding Ascii answer.c

$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c', '/clang:-fno-builtin')
Invoke-TestTool clang.exe @flags rt.c
Invoke-Mold /lib /out:rt.lib rt.obj
foreach ($mode in 'full', 'thin') {
    $other = if ($mode -eq 'full') { 'thin' } else { 'full' }
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" main.c
    Invoke-TestTool clang.exe @flags "/clang:-flto=$other" first.c second.c answer.c
    Invoke-Mold /lib /out:answer.lib answer.obj
    New-TestExe main.obj rt.lib
    Test-ExitCode 42
}
