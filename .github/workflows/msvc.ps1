param($Arch, $Script)

$ErrorActionPreference = 'Stop'
$hostArch = if ($Arch -eq 'x86') { 'x64' } else { $Arch }
$tools = if ($Arch -eq 'arm64') { 'ARM64' } else { 'x86.x64' }
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.$tools -property installationPath
& "$vs\Common7\Tools\Launch-VsDevShell.ps1" -SkipAutomaticLocation -Arch $Arch -HostArch $hostArch
$env:PATH = "$vs\VC\Tools\Llvm\$hostArch\bin;$env:PATH"
Get-Command clang.exe, llvm-ar.exe | Out-Null

& $Script
exit $LASTEXITCODE
