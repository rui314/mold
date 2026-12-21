. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# LLVM must leave a call to an overridden weak definition preemptible.
@'
__attribute__((weak)) int hook(int n) { return n + 3; }
int start(void) { return hook(38); }
'@ | Set-Content -Encoding Ascii main.c
'int hook(int n) { return n + 4; }' | New-TestObject hook.c /Zl /GS-

$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c')
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" main.c
    New-TestExe main.obj
    Test-ExitCode 41
    New-TestExe main.obj hook.obj
    Test-ExitCode 42

    # The Full LTO and ThinLTO optimizers also compile separately.
    $other = if ($mode -eq 'full') { 'thin' } else { 'full' }
    Invoke-TestTool clang.exe @flags "/clang:-flto=$other" /Foother.obj hook.c
    New-TestExe main.obj other.obj
    Test-ExitCode 42
}
