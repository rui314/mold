. "$PSScriptRoot/common.ps1"

# A library on the command line contributes its members to the output.
# Replacing a.lib must preserve its members and ignore the repeated
# path to b.obj.
'int a(void) { return 20; }' | New-TestObject a.c /Zl /GS-
'int b(void) { return 22; }' | New-TestObject b.c /Zl /GS-
Invoke-Mold /lib a.obj
Invoke-Mold /lib /out:a.lib a.lib b.obj b.obj

# The first member is the last object, with no symbol index before it.
$first = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes('a.lib'), 8, 16)
if ($first.TrimEnd() -ne 'b.obj/') { throw "unexpected first member $first" }
Remove-Item a.obj, b.obj

'int a(void), b(void); int start(void) { return a() + b(); }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj a.lib /wholearchive:a.lib
Test-ExitCode 42
