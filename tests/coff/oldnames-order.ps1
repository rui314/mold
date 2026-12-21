. "$PSScriptRoot/common.ps1"

# MSVC's OLDNAMES.lib has weak aliases access -> _access and
# __imp_access -> __imp__access. Both names participate in library order.
@'
int access(const char *, int);
int _access(const char *p, int n) { return 11; }
int start(void) { return access("unused", 0); }
'@ | New-TestObject direct.c /Zl /GS-
@'
__declspec(dllimport) int access(const char *, int);
static int local(const char *p, int n) { return 11; }
int (*__imp__access)(const char *, int) = local;
int start(void) { return access("unused", 0); }
'@ | New-TestObject indirect.c /Zl /GS-
@'
int access(const char *p, int n) { return 22; }
int (*__imp_access)(const char *, int) = access;
'@ | New-TestObject other.c /Zl /GS-
Invoke-Mold /lib /out:other.lib other.obj
foreach ($main in 'direct.obj', 'indirect.obj') {
    New-TestExe $main OLDNAMES.lib other.lib
    Test-ExitCode 11
    New-TestExe $main other.lib OLDNAMES.lib
    Test-ExitCode 22
}
