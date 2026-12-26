. "$PSScriptRoot/common.ps1"

# Read two large .debug$T sections at different offsets in the same
# archive. Each has 256 KiB of identical LF_ARGLIST records followed by
# one LF_STRING_ID that must survive type merging.
foreach ($name in 'one', 'two') {
    @'
#pragma section(".debug$T", read)
struct Args { unsigned short length, kind; unsigned count, args[8190]; };
struct String { unsigned short length, kind; unsigned id; char name[16]; };
#define ARGS {32766, 0x1201, 8190, {0}}
__declspec(allocate(".debug$T")) const struct {
    unsigned signature;
    struct Args args[8];
    struct String string;
} types_NAME = {4, {ARGS, ARGS, ARGS, ARGS, ARGS, ARGS, ARGS, ARGS},
                {22, 0x1605, 0, "from-member-NAME"}};
int NAME(void) { return 21; }
'@.Replace('NAME', $name) | New-TestObject "$name.c" /Zl /GS-
}
Invoke-TestTool lib.exe /nologo /out:types.lib one.obj two.obj
'int one(void); int two(void); int start(void) { return one() + two(); }' |
    New-TestObject main.c /Zl /GS-
New-TestExe /debug main.obj types.lib
Test-ExitCode 42
foreach ($name in 'one', 'two') {
    if (!(Test-FileContains test.pdb "from-member-$name")) { throw "missing type from $name.obj" }
}
