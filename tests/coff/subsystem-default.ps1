. "$PSScriptRoot/common.ps1"

# An explicit default restores inference. A missing version inherits
# the preceding directive's version.
@'
#pragma comment(linker, "/subsystem:console,6.2")
#pragma comment(linker, "/subsystem:default")
void WinMain(void) {}
void WinMainCRTStartup(void) {}
'@ | New-TestObject gui.c /Zl /GS-
Invoke-Mold /subsystem:console /out:test.exe gui.obj
$image = [IO.File]::ReadAllBytes('test.exe')
$opt = [BitConverter]::ToInt32($image, 0x3c) + 24
if ([BitConverter]::ToUInt16($image, $opt + 68) -ne 2) { throw 'expected Windows GUI' }
if ([BitConverter]::ToUInt16($image, $opt + 50) -ne 2) { throw 'expected version 6.2' }
