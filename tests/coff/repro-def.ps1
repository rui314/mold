. "$PSScriptRoot/common.ps1"

# No object files are needed to reproduce an import library.
New-Item -ItemType Directory src, bin | Out-Null
@'
LIBRARY example.dll
EXPORTS
  function
'@ | Set-Content -Encoding ASCII src/example.def
Test-LinkError '/machine' /def:src/example.def
Invoke-Mold /repro /machine:$machine /def:src/example.def /implib:bin/example.lib
Move-Item bin/example.lib first.lib
Invoke-TestTool tar.exe -xf bin/example.lib.repro.tar
Remove-Item src, bin -Recurse -Force

Set-Location example.lib.repro
Invoke-Mold '@response.txt'
Invoke-TestTool fc.exe /b ..\first.lib example.lib
