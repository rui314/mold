. "$PSScriptRoot/common.ps1"

[IO.File]::WriteAllBytes('invalid.obj', [byte[]](0x64, 0x86, 1, 0))
Test-LinkError 'invalid\.obj: truncated COFF header' invalid.obj
