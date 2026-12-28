param($Arch, $Script)

$ErrorActionPreference = 'Stop'
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
& "$vs\Common7\Tools\Launch-VsDevShell.ps1" -SkipAutomaticLocation -Arch $Arch -HostArch x64
$env:PATH = "$vs\VC\Tools\Llvm\x64\bin;$env:PATH"
Get-Command clang.exe, llvm-ar.exe | Out-Null

& $Script
exit $LASTEXITCODE
