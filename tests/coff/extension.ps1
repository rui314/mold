. "$PSScriptRoot/common.ps1"

# The librarian opens foo as written. The linker opens foo.obj and
# foo.lib even though the extensionless file also exists.
'int f(void); int start(void) { return f(); }' | New-TestObject foo.c /Zl /GS-
'int f(void) { return 42; }' | New-TestObject f.c /Zl /GS-
Move-Item f.obj foo
Invoke-Mold /lib /out:foo.lib foo
New-TestExe foo /wholearchive:foo
Test-ExitCode 42
