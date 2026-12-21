. "$PSScriptRoot/common.ps1"

# A thin library can refer to objects by relative or absolute paths.
# Neither object is present in the .lib itself.
New-Item -ItemType Directory obj, lib | Out-Null
'int a(void) { return 30; }' | New-TestObject a.c /Zl /GS- /Foobj/a.obj
'int b(void) { return 12; }' | New-TestObject b.c /Zl /GS- /Foobj/b.obj
Invoke-Mold /lib /llvmlibthin /out:lib/both.lib obj/a.obj "$PWD\obj\b.obj"
'int a(void), b(void); int start(void) { return a() + b(); }' | New-TestObject main.c /Zl /GS-
New-TestExe /repro /libpath:lib /wholearchive:both.lib main.obj
Invoke-TestTool tar.exe -xf test.exe.repro.tar
Remove-Item obj, lib, main.obj, startup.obj -Recurse -Force

Set-Location test.exe.repro
Invoke-Mold '@response.txt'
Test-ExitCode 42
