. "$PSScriptRoot/common.ps1"

# /opt:noref must not put CodeView metadata into the loaded image.
@'
#pragma section(".debug$H", read)
__declspec(allocate(".debug$H")) const char hashes[] = "mold-type-hashes";
int start(void) { return 42; }
'@ | New-TestObject hash.c /Zl /GS-
if (!(Test-FileContains hash.obj mold-type-hashes)) { throw 'missing test section' }

foreach ($mode in '/debug:none', '/debug:ghash') {
    New-TestExe hash.obj $mode /opt:noref
    Test-ExitCode 42
    if ((Test-Path -LiteralPath test.pdb) -ne ($mode -eq '/debug:ghash')) {
        throw "unexpected PDB output for $mode"
    }
    if (Test-FileContains test.exe mold-type-hashes) { throw 'type hashes leaked into PE image' }
}
