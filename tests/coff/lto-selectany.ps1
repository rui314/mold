. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# A selectany definition can be coalesced with another COMDAT, but a
# regular definition of the same name must still cause a duplicate.
'extern int value; int start(void) { return value; }' | New-TestObject main.c /Zl /GS-
'__declspec(selectany) int value = 42;' | Set-Content -Encoding ASCII any.c
'int value = 11;' | Set-Content -Encoding ASCII regular.c

$flags = @('--driver-mode=cl', '/nologo', '/c', '/Zl', '/GS-', '/O2')
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe @flags "/clang:-flto=$mode" any.c
    foreach ($other in 'full', 'thin') {
        Invoke-TestTool clang.exe @flags "/clang:-flto=$other" regular.c
        Test-LinkError 'duplicate symbol: value' main.obj any.obj regular.obj
        Test-LinkError 'duplicate symbol: value' main.obj regular.obj any.obj
        Invoke-TestTool clang.exe @flags "/clang:-flto=$other" /Focopy.obj any.c
        New-TestExe main.obj any.obj copy.obj
        Test-ExitCode 42
    }
}
