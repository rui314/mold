. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# This object is instrumented, but the link does not request a CFG
# table. ICF runs before the linker assigns the flags and count.
@'
@feat.00 = 0x800
.section .text,"xr",discard,get_flags
.globl get_flags
get_flags:
    movl $__guard_flags, %eax
    ret
.section .text,"xr",discard,get_count
.globl get_count
get_count:
    movl $__guard_fids_count, %eax
    ret
'@ | Set-Content -Encoding ASCII guard.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c guard.s -o guard.obj

@'
int get_flags(void);
int get_count(void);
int start(void) {
    return get_flags() == 0x100 && get_count() == 0;
}
'@ | New-TestObject main.c /GS- /Zl

New-TestExe main.obj guard.obj '/opt:ref,icf'
Test-ExitCode 1

# Absolute zero definitions are placeholders too. The linker still
# supplies the final values and must distinguish the two references.
@'
.globl __guard_flags
.set __guard_flags, 0
.globl __guard_fids_count
.set __guard_fids_count, 0
'@ | Set-Content -Encoding ASCII zero.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c zero.s -o zero.obj
New-TestExe main.obj guard.obj zero.obj '/opt:ref,icf'
Test-ExitCode 1

".globl __guard_flags`n.set __guard_flags, 7" | Set-Content -Encoding ASCII bad.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c bad.s -o bad.obj
Test-LinkError 'duplicate symbol: __guard_flags' main.obj guard.obj bad.obj
