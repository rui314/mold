. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Full LTO combines the two sources in one object. ThinLTO emits two
# objects. Both PDBs should lead CDB back to the original source files.
@'
__declspec(noinline) int answer(int n) {
    volatile int result = n + 2;
    return result;
}
'@ | Set-Content -Encoding ASCII answer.c
@'
int answer(int);
int main(void) {
    volatile int n = 40;
    volatile int m = answer(n);
    return m;
}
'@ | Set-Content -Encoding ASCII main.c

foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /MD /Z7 /O2 /c "/clang:-flto=$mode" main.c answer.c
    Invoke-Mold /debug:full '/opt:ref,icf' /out:sample.exe main.obj answer.obj
    Remove-Item main.obj, answer.obj

    $log = @'
bp `sample!answer.c:3`
g
dv /t
k 2
g
q
'@ | Invoke-TestCdb sample.exe 42

    if ($log -notmatch 'int result = 0n42') { throw "$mode LTO lost the local variable" }
    if ($log -notmatch 'answer\.c @ 3\]' -or $log -notmatch 'main\.c @ \d+\]') {
        throw "$mode LTO lost source lines in the stack trace"
    }
}
