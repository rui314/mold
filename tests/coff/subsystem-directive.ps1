. "$PSScriptRoot/common.ps1"

# A subsystem version supplied by .drectve overrides the command line
# and sets both version fields of the PE optional header.
@'
#pragma comment(linker, "/subsystem:windows,6.3")
void start(void) {}
'@ | New-TestObject app.c /Zl /GS-
Invoke-Mold /entry:start '/subsystem:console,6.1' /out:test.exe app.obj
$image = [IO.File]::ReadAllBytes('test.exe')
$opt = [BitConverter]::ToInt32($image, 0x3c) + 24
if ([BitConverter]::ToUInt16($image, $opt + 68) -ne 2) { throw 'expected Windows GUI' }
foreach ($off in 40,48) {
    $major = [BitConverter]::ToUInt16($image, $opt + $off)
    $minor = [BitConverter]::ToUInt16($image, $opt + $off + 2)
    if ($major -ne 6 -or $minor -ne 3) { throw "expected 6.3, got $major.$minor" }
}

# An explicit /osversion still wins over the inferred OS version.
Invoke-Mold /entry:start /osversion:6.5 /out:test.exe app.obj
$image = [IO.File]::ReadAllBytes('test.exe')
if ([BitConverter]::ToUInt16($image, $opt + 42) -ne 5) { throw 'expected OS version 6.5' }
if ([BitConverter]::ToUInt16($image, $opt + 50) -ne 3) { throw 'expected subsystem version 6.3' }
