. "$PSScriptRoot/common.ps1"

'int f(void) { return 42; }' | New-TestObject a.c /Zl /GS-
@'
LIBRARY a.dll
EXPORTS
  answer=f @17 NONAME
'@ | Set-Content -Encoding ASCII a.def
Invoke-Mold /dll /noentry /out:a.dll /def:a.def a.obj

'int answer(void); int start(void) { return answer(); }' | New-TestObject b.c /Zl /GS-
New-TestExe b.obj a.lib
Test-ExitCode 42
