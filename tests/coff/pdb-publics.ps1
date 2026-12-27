. "$PSScriptRoot/common.ps1"

# Compile without private symbols. To place the breakpoint and report
# the current function, CDB must use both indexes of the public stream.
@'
__declspec(noinline) int zebra(void) { return 40; }
__declspec(noinline) int apple(void) { return 2; }
int start(void) { return zebra() + apple(); }
'@ | New-TestObject names.c /Zl /GS- /Od

New-TestExe names.obj /debug:full
Remove-Item names.obj, startup.obj
$log = @'
bp test!zebra
g
ln @$ip
g
q
'@ | Invoke-TestCdb test.exe 42

# Match "(address) test!zebra" from ln. The breakpoint itself also
# prints "test!zebra:" even if the subsequent lookup fails.
if ($log -notmatch 'Breakpoint 0 hit' -or $log -notmatch '\)\s+test!zebra\b') {
    throw 'could not look up a public symbol by name and address'
}
