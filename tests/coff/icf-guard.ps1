. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# This object is instrumented, but the link does not request a CFG
# table. ICF runs before the linker assigns the flags and count.
@"
@feat.00 = 0x800
.macro get_value sym
#ifdef __aarch64__
    ldr w0, 1f
    ret
1:  .long \sym
#else
    movl `$\sym, %eax
    ret
#endif
.endm
.section .text,"xr",discard,${prefix}get_flags
.globl ${prefix}get_flags
${prefix}get_flags:
    get_value ${prefix}__guard_flags
.section .text,"xr",discard,${prefix}get_count
.globl ${prefix}get_count
${prefix}get_count:
    get_value ${prefix}__guard_fids_count
"@ | Set-Content -Encoding ASCII guard.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c guard.S -o guard.obj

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
@"
.globl ${prefix}__guard_flags
.set ${prefix}__guard_flags, 0
.globl ${prefix}__guard_fids_count
.set ${prefix}__guard_fids_count, 0
"@ | Set-Content -Encoding ASCII zero.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c zero.s -o zero.obj
New-TestExe main.obj guard.obj zero.obj '/opt:ref,icf'
Test-ExitCode 1

".globl ${prefix}__guard_flags`n.set ${prefix}__guard_flags, 7" | Set-Content -Encoding ASCII bad.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c bad.s -o bad.obj
Test-LinkError "duplicate symbol: ${prefix}__guard_flags" main.obj guard.obj bad.obj
