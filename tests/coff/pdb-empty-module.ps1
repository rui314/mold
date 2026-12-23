. "$PSScriptRoot/common.ps1"

# rustc creates a symbols.o containing only undefined references in a
# different temporary directory on each invocation. Its filename must
# not affect the PDB or the GUID embedded in the executable.
'fn main() { std::process::exit(42); }' | Set-Content -Encoding ASCII main.rs
$flags = @('-C', 'linker-flavor=msvc', '-C', "linker=$env:mold", '-C', 'debuginfo=2')

Invoke-TestTool rustc @flags main.rs -o test.exe
Test-ExitCode 42
Move-Item test.exe first.exe
Move-Item test.pdb first.pdb

Invoke-TestTool rustc @flags main.rs -o test.exe
Test-ExitCode 42
Invoke-TestTool fc.exe /b first.pdb test.pdb
Invoke-TestTool fc.exe /b first.exe test.exe
