. "$PSScriptRoot/common.ps1"

# The archive is in a different directory from both the response file
# and the object. Replacing the object must affect the next link.
New-Item -ItemType Directory obj, lib | Out-Null
'int f(void) { return 1; }' | New-TestObject f.c /Zl /GS- /Foobj/f.obj
'obj/f.obj' | Set-Content -Encoding ASCII objects.rsp
Invoke-Mold /lib /out:lib/f.lib /ignore:4221 /llvmlibthin /WX '@objects.rsp'
# The name table follows the signature directly, without a symbol index.
if (!(Test-FileContains lib/f.lib "!<thin>`n//")) { throw 'expected a thin archive' }
if (!(Test-FileContains lib/f.lib '../obj/f.obj')) { throw 'expected an archive-relative path' }

'int f(void) { return 42; }' | New-TestObject f.c /Zl /GS- /Foobj/f.obj
'int f(void); int start(void) { return f(); }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj lib/f.lib
Test-ExitCode 42
