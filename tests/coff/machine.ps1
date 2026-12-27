. "$PSScriptRoot/common.ps1"

@'
#include <stdio.h>
int main(void) {
    puts("Hello, world!");
    return 0;
}
'@ | New-TestObject hello.c

# Both an inferred target and an explicit /machine must produce a
# native executable, even on systems that can emulate the other target.
$header = [IO.File]::ReadAllBytes('hello.obj')
$expected = [BitConverter]::ToUInt16($header, 0)
foreach ($options in @(), @("/machine:$machine")) {
    Invoke-Mold @options hello.obj
    $image = [IO.File]::ReadAllBytes('hello.exe')
    $pe = [BitConverter]::ToInt32($image, 0x3c)
    if ([BitConverter]::ToUInt16($image, $pe + 4) -ne $expected) { throw 'wrong PE machine' }
    $output = & .\hello.exe
    if ($LASTEXITCODE -ne 0 -or $output -cne 'Hello, world!') { throw 'hello.exe failed' }
}

$other = if ($machine -eq 'arm64') { 'x64' } else { 'arm64' }
Test-LinkError 'incompatible machine|unsupported target' /machine:$other hello.obj
