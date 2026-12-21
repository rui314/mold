. "$PSScriptRoot/common.ps1"

'int f(void) { return 42; }' | New-TestObject a.c /Zl /GS-
"LIBRARY a
EXPORTS f" | Set-Content -Encoding ASCII a.def

# A warning promoted to an error must also stop a /lib invocation
# before it can replace an existing archive or import library.
function Test-LibraryWarning([string] $Name) {
    'original' | Set-Content -Encoding ASCII $Name
    $ErrorActionPreference = 'Continue'
    $log = & $env:mold /lib /wx /debug:fastlink "/out:$Name" @args 2>&1 | Out-String
    if ($LASTEXITCODE -ne 1 -or $log -notmatch 'error:.*fastlink') { throw "expected error, got $log" }
    if ((Get-Content $Name) -ne 'original') { throw "overwrote $Name" }
}
Test-LibraryWarning a.lib a.obj
Test-LibraryWarning import.lib /def:a.def
