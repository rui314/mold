. "$PSScriptRoot/common.ps1"

@'
__declspec(noinline) int answer(int n) {
    volatile int result = n + 2;
    return result;
}
int main(void) { return answer(40); }
'@ | New-TestObject sample.c /MD /Od /Zi /Fdtypes.pdb

Invoke-Mold /out:sample.exe /debug:full sample.obj
Remove-Item sample.obj, types.pdb

# A source breakpoint should stop after the assignment. At that point
# the debugger can inspect the local variable and unwind to main.
$log = @'
bp `sample!sample.c:3`
g
dv /t
k 2
g
q
'@ | Invoke-TestCdb sample.exe 42

if ($log -notmatch 'int result = 0n42') { throw 'missing local variable' }
if ($log -notmatch 'sample!answer\+' -or $log -notmatch 'sample!main\+') {
    throw 'missing stack frames'
}
