. "$PSScriptRoot/common.ps1"

# A response file can itself name a response file. Capture the arguments
# from both and the libraries found through the original LIB setting.
New-Item -ItemType Directory 'source files', 'build dir' | Out-Null
'int main(void) { return 42; }' | New-TestObject main.c /MD '/Fosource files\main.obj'
'"source files\main.obj"' | Set-Content -Encoding Unicode 'source files\inner.rsp'
'@"source files\inner.rsp" /repro' | Set-Content -Encoding ASCII outer.rsp
$env:LINK = '/subsystem:console /map:"build dir\test.map"'
$env:_LINK_ = '/out:"build dir\my app.exe"'
Invoke-Mold '@outer.rsp'
$hash = (Get-FileHash 'build dir\my app.exe').Hash
Invoke-TestTool tar.exe -xf 'build dir\my app.exe.repro.tar'
Remove-Item 'source files', 'build dir', outer.rsp -Recurse -Force

$env:LIB = ''
$env:LINK = 'missing.obj'
$env:_LINK_ = '/out:wrong.exe'
Set-Location 'my app.exe.repro'
if ((Get-Content version.txt) -notmatch '^mold ') { throw 'missing linker version' }
Invoke-Mold '@response.txt'
Test-ExitCode 42 '.\my app.exe'
if ($hash -ne (Get-FileHash 'my app.exe').Hash) { throw 'different executable' }
if (!(Test-Path test.map)) { throw 'missing map' }
if (Test-Path '*.repro.tar') { throw 'replay created another archive' }
