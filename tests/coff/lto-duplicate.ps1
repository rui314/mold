. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Optimizing the call away must not hide a second strong definition.
'int f(void) { return 42; } int start(void) { return f(); }' | Set-Content -Encoding Ascii main.c
'int f(void) { return 7; }' | New-TestObject other.c /Zl /GS-
$flags = @('--driver-mode=cl', '/nologo', '/GS-', '/Zl', '/O2', '/c')
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" main.c
    Test-LinkError 'duplicate symbol: f' main.obj other.obj
    Test-LinkError 'duplicate symbol: f' other.obj main.obj
    foreach ($second in 'full', 'thin') {
        Invoke-TestTool clang.exe @flags "/clang:-flto=$second" /Fobitcode.obj other.c
        Test-LinkError 'duplicate symbol: f' main.obj bitcode.obj
        Invoke-Mold /lib /out:dormant.lib bitcode.obj
        New-TestExe main.obj dormant.lib
        Test-ExitCode 42
    }
}
