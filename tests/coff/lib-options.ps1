. "$PSScriptRoot/common.ps1"

'int f(void) { return 42; }' | New-TestObject a.c /Zl /GS-
"LIBRARY a
EXPORTS f" | Set-Content -Encoding ASCII a.def

# Reject linker-only options before opening either kind of output.
function Test-LibraryError([string] $Name, [string] $Option) {
    'original' | Set-Content -Encoding ASCII $Name
    $ErrorActionPreference = 'Continue'
    $log = & $env:mold /lib $Option "/out:$Name" @args 2>&1 | Out-String
    if ($LASTEXITCODE -ne 1 -or !$log.Contains("unsupported option $Option")) {
        throw "expected error, got $log"
    }
    if ((Get-Content $Name) -ne 'original') { throw "overwrote $Name" }
}
Test-LibraryError a.lib /debug:fastlink a.obj
Test-LibraryError import.lib /repro /def:a.def
