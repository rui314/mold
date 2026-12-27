. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The exact spelling of /entry wins over a C++ match even when the
# entry symbol names a weak external with an object-local fallback.
@"
.weak ${prefix}f
.set ${prefix}f, ${prefix}w
.weak ${prefix}w
.set ${prefix}w, ${prefix}g
.globl ${prefix}g
${prefix}g:
#ifdef __aarch64__
    mov w0, #42
    adrp x16, __imp_ExitProcess
    ldr x16, [x16, :lo12:__imp_ExitProcess]
    br x16
#elif defined(__i386__)
    pushl `$42
    call *__imp__ExitProcess@4
#else
    movl `$42, %ecx
    jmp *__imp_ExitProcess(%rip)
#endif
"@ | Set-Content -Encoding ASCII entry.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c entry.S -o entry.obj
@'
extern "C" __declspec(dllimport) void __stdcall ExitProcess(unsigned);
void f() { ExitProcess(88); }
'@ | New-TestObject other.cpp /GS- /Zl

$data = [IO.File]::ReadAllBytes('entry.obj')
$weak = Get-WeakExternal $data "${prefix}w"
foreach ($search in 1, 2) {
    $data[$weak.Aux + 4] = $search
    [IO.File]::WriteAllBytes('entry.obj', $data)
    Invoke-Mold /lib /out:entry.lib entry.obj
    foreach ($file in 'entry.obj', 'entry.lib') {
        Invoke-Mold /entry:f /subsystem:console /out:test.exe $file other.obj kernel32.lib
        Test-ExitCode 42
    }
}
