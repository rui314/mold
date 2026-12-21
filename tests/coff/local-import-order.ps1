. "$PSScriptRoot/common.ps1"

# A reference from discarded code must not leave a hole between the
# live slots. Declare the slots in reverse alphabetical order.
@'
extern int (*__imp_zulu)(void);
extern int *__imp_value;
extern int (*__imp_alpha)(void);

__declspec(dllimport) int middle(void);
int unused(void) { return middle(); }

int start(void) {
    if ((unsigned __int64)&__imp_zulu - (unsigned __int64)&__imp_value != 8 ||
        (unsigned __int64)&__imp_value - (unsigned __int64)&__imp_alpha != 8)
        return 1;
    return __imp_zulu() + *__imp_value + __imp_alpha();
}
'@ | New-TestObject main.c /Zl /GS- /Gy
@'
int alpha(void) { return 10; }
int middle(void) { return 11; }
int value = 30;
int zulu(void) { return 2; }
'@ | New-TestObject local.c /Zl /GS- /Gy

New-TestExe main.obj local.obj /opt:ref
Test-ExitCode 42
