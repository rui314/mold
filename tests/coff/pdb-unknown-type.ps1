. "$PSScriptRoot/common.ps1"

# A newer compiler can introduce a type leaf we do not recognize.
# Keep both records and issue just one warning for this leaf kind.
@'
#pragma section(".debug$T", read)
struct Record { unsigned short length, kind; char data[12]; };
__declspec(allocate(".debug$T")) const struct {
    unsigned signature;
    struct Record records[2];
} types = {4, {{14, 0x7f01, "first-type"}, {14, 0x7f01, "second-type"}}};
int start(void) { return 42; }
'@ | New-TestObject sample.c /Zl /GS-

$ErrorActionPreference = 'Continue'
$log = New-TestExe /debug sample.obj 2>&1 | ForEach-Object { "$_" } | Out-String
if ([regex]::Matches($log, 'warning: unknown CodeView type 0x7f01').Count -ne 1) {
    throw "expected one warning, got $log"
}
Test-ExitCode 42
foreach ($name in 'first-type', 'second-type') {
    if (!(Test-FileContains test.pdb $name)) { throw "missing record $name" }
}

Test-LinkError 'error: unknown CodeView type 0x7f01' /debug /wx sample.obj
if ((Test-Path bad.exe) -or (Test-Path bad.pdb)) { throw 'published output after /wx error' }
