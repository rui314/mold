. "$PSScriptRoot/common.ps1"

# rustc creates a symbols.o containing only undefined references in a
# different temporary directory on each invocation. Its filename must
# not affect the PDB or the GUID embedded in the executable.
'fn main() { std::process::exit(42); }' | Set-Content -Encoding ASCII main.rs
$flags = @('-C', 'linker-flavor=msvc', '-C', "linker=$env:mold", '-C', 'debuginfo=2')

Invoke-TestTool rustc @flags main.rs -o test.exe
Test-ExitCode 42
$exe = (Get-FileHash test.exe).Hash
$pdb = (Get-FileHash test.pdb).Hash
Remove-Item test.exe, test.pdb
Invoke-TestTool rustc @flags main.rs -o test.exe
Test-ExitCode 42
if ($pdb -ne (Get-FileHash test.pdb).Hash) { throw 'empty module changed PDB' }
if ($exe -ne (Get-FileHash test.exe).Hash) { throw 'empty module changed EXE' }
