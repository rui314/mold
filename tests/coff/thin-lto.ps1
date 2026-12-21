. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# A call can survive ThinLTO even if both modules are bitcode. The
# defining module must still emit a body that the other one can use.
@'
__declspec(noinline) int add(int x) {
  volatile int n = 2;
  return x + n;
}
'@ | Set-Content -Encoding ASCII add.c
'int add(int); int start(void) { return add(40); }' | Set-Content -Encoding ASCII main.c
Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c /clang:-flto=thin main.c add.c

New-TestExe main.obj add.obj
Test-ExitCode 42
