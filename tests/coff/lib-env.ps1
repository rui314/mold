. "$PSScriptRoot/common.ps1"

# Only the linker takes options from LINK and _LINK_. In particular,
# an output path meant for the executable must not rename a library.
'int answer(void) { return 42; }' | New-TestObject answer.c /Zl /GS-
'int answer(void); int start(void) { return answer(); }' | New-TestObject main.c /Zl /GS-
'/lib /out:answer.lib answer.obj' | Set-Content -Encoding ASCII args.rsp
$env:LINK = 'main.obj'
$env:_LINK_ = '/out:program.exe'
$env:MOLD_REPRO = '1'
Invoke-Mold '@args.rsp'
if (Test-Path answer.lib.repro.tar) { throw 'unexpected repro archive' }
Remove-Item Env:MOLD_REPRO
New-TestExe answer.lib
Test-ExitCode 42 '.\program.exe'
