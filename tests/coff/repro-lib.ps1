. "$PSScriptRoot/common.ps1"

# The librarian reads the objects referenced by a thin input archive.
# If /out is omitted, the first such object determines the output name.
New-Item -ItemType Directory obj | Out-Null
'int f(void) { return 42; }' | New-TestObject f.c /Zl /GS- /Foobj/f.obj
Invoke-Mold /lib /llvmlibthin /out:thin.lib obj/f.obj
Invoke-Mold /lib /repro thin.lib
Invoke-TestTool tar.exe -xf obj/f.lib.repro.tar
Remove-Item obj, thin.lib -Recurse -Force

Set-Location f.lib.repro
Invoke-Mold '@response.txt'
'int f(void); int start(void) { return f(); }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj f.lib
Test-ExitCode 42
