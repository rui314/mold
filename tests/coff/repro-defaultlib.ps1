. "$PSScriptRoot/common.ps1"

# A relative /defaultlib in an object is searched from the original
# working directory. A file next to response.txt must not override it.
New-Item -ItemType Directory obj, libs | Out-Null
'int value(void) { return 42; }' | New-TestObject value.c /Zl /GS- /Foobj/value.obj
Invoke-Mold /lib /out:libs/answer.lib obj/value.obj
@'
#pragma comment(lib,"answer")
int value(void);
int start(void) { return value(); }
'@ | New-TestObject main.c /Zl /GS- /Foobj/main.obj
New-TestExe /repro /libpath:libs obj/main.obj
Invoke-TestTool tar.exe -xf test.exe.repro.tar
Remove-Item libs, obj, startup.obj -Recurse -Force

Set-Location test.exe.repro
'wrong library' | Set-Content -Encoding ASCII answer.lib
Invoke-Mold '@response.txt'
Test-ExitCode 42
