. "$PSScriptRoot/common.ps1"

# selectany permits the linker to discard other selectany definitions
# of the same name. An ordinary definition still conflicts in either order.
'int value = 42; int start(void) { return value; }' | New-TestObject a.c /Zl /GS-
'__declspec(selectany) int value = 13; int other = 1;' | New-TestObject b.c /Zl /GS-
Test-LinkError "duplicate symbol: ${prefix}value" a.obj b.obj
Test-LinkError "duplicate symbol: ${prefix}value" b.obj a.obj

# The conflict matters only if some other symbol pulls in the member.
Invoke-TestTool lib.exe /nologo /out:b.lib b.obj
New-TestExe a.obj b.lib
Test-ExitCode 42
Test-LinkError "duplicate symbol: ${prefix}value" a.obj b.lib /include:${prefix}other
