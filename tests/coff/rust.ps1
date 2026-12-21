. "$PSScriptRoot/common.ps1"

Set-Content -Encoding ASCII -Path main.rs -Value 'fn main() { std::process::exit(42); }'
Invoke-TestTool rustc '-C' 'linker-flavor=msvc' '-C' "linker=$env:mold" main.rs '-o' test.exe
Test-ExitCode 42
