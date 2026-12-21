. "$PSScriptRoot/common.ps1"

# No object files are needed to reproduce an import library.
New-Item -ItemType Directory src, bin | Out-Null
@'
LIBRARY example.dll
EXPORTS
  function
'@ | Set-Content -Encoding ASCII src/example.def
Invoke-Mold /lib /repro /def:src/example.def /out:bin/example.lib
$hash = (Get-FileHash bin/example.lib).Hash
Invoke-TestTool tar.exe -xf bin/example.lib.repro.tar
Remove-Item src, bin -Recurse -Force

Set-Location example.lib.repro
Invoke-Mold '@response.txt'
if ($hash -ne (Get-FileHash example.lib).Hash) { throw 'different import library' }
