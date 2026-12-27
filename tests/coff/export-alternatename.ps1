. "$PSScriptRoot/common.ps1"

# An alternate spelling alone does not create a C++ definition.
# The result is independent of when the linker sees the directive.
@"
#pragma comment(linker, "/alternatename:?answer@@YAHXZ=${prefix}actual")
int actual(void) { return 42; }
int start(void) { return 0; }
"@ | New-TestObject trigger.c /Zl /GS-
Invoke-Mold /lib /out:trigger.lib trigger.obj
Test-LinkError "undefined symbol: ${prefix}answer" /export:answer trigger.obj
Test-LinkError "undefined symbol: ${prefix}answer" /machine:$machine /export:answer trigger.lib
Test-LinkError "undefined symbol: ${prefix}answer" /machine:$machine /export:answer "/alternatename:?answer@@YAHXZ=${prefix}actual" trigger.lib
Invoke-Mold /machine:$machine /dll /noentry /include:${prefix}start '/export:?answer@@YAHXZ' /out:api.dll trigger.lib
