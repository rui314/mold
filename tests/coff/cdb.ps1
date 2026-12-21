. "$PSScriptRoot/common.ps1"

# Debugging Tools for Windows is an optional component of the Windows SDK.
$cdb = Get-Command cdb.exe -ErrorAction SilentlyContinue
if (!$cdb -and $env:WindowsSdkDir) {
    $cdb = Get-Command "$env:WindowsSdkDir\Debuggers\x64\cdb.exe" -ErrorAction SilentlyContinue
}
if (!$cdb) {
    Write-Output 'cdb.exe unavailable, skipped'
    exit 0
}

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
@'
bp `sample!sample.c:3`
g
dv /t
k 2
g
q
'@ | Set-Content -Encoding ASCII commands.txt

$log = & $cdb -lines -y . -srcpath . -cf commands.txt sample.exe | Out-String
$status = $LASTEXITCODE
Write-Output $log
if ($status -ne 42) { throw "debuggee exited with $status" }
if ($log -notmatch 'int result = 0n42') { throw 'missing local variable' }
if ($log -notmatch 'sample!answer\+' -or $log -notmatch 'sample!main\+') {
    throw 'missing stack frames'
}
