. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# The IR uses an intrinsic. Only after code generation does a call to
# memset select the archive member, which itself needs the callback note.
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
void note(void);
void *memset(void *dst, int ch, unsigned long long count) {
  volatile unsigned char *p = dst;
  while (count--)
    *p++ = (unsigned char)ch;
  note();
  return dst;
}
'@ | Set-Content -Encoding Ascii rt.c
$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c', '/clang:-fno-builtin')
# Even after internalization, the selected bitcode definition takes
# precedence over a competing definition in a lazy archive member.
'void note(void) {}' | Set-Content -Encoding Ascii duplicate.c
Invoke-TestTool clang.exe @flags duplicate.c
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" main.c
    foreach ($rt in '/clang:-fno-lto', "/clang:-flto=$mode") {
        Invoke-TestTool clang.exe @flags $rt rt.c
        Invoke-Mold /lib /out:runtime.lib rt.obj
        New-TestExe main.obj runtime.lib
        Test-ExitCode 42
        Invoke-Mold /lib /out:competing.lib rt.obj duplicate.obj
        New-TestExe main.obj competing.lib
        Test-ExitCode 42
    }
}
