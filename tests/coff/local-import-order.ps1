. "$PSScriptRoot/common.ps1"

# A reference from discarded code must not leave a hole between the
# live slots. Declare the slots in reverse alphabetical order.
@"
extern int (*${imp}zulu)(void);
extern int *${imp}value;
extern int (*${imp}alpha)(void);

__declspec(dllimport) int middle(void);
int unused(void) { return middle(); }

int start(void) {
    if ((unsigned __int64)&${imp}zulu - (unsigned __int64)&${imp}value != sizeof(void *) ||
        (unsigned __int64)&${imp}value - (unsigned __int64)&${imp}alpha != sizeof(void *))
        return 1;
    return ${imp}zulu() + *${imp}value + ${imp}alpha();
}
"@ | New-TestObject main.c /Zl /GS- /Gy
@'
int alpha(void) { return 10; }
int middle(void) { return 11; }
int value = 30;
int zulu(void) { return 2; }
'@ | New-TestObject local.c /Zl /GS- /Gy

New-TestExe main.obj local.obj /opt:ref
Test-ExitCode 42
