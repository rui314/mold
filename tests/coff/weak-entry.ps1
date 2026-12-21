. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# The exact spelling of /entry wins over a C++ match even when the
# entry symbol names a weak external with an object-local fallback.
@'
.weak f
.set f, w
.weak w
.set w, g
.globl g
g:
    movl $42, %ecx
    jmp *__imp_ExitProcess(%rip)
'@ | Set-Content -Encoding ASCII entry.s
Invoke-TestTool clang.exe --target=x86_64-pc-windows-msvc -c entry.s -o entry.obj
@'
extern "C" __declspec(dllimport) void ExitProcess(unsigned);
void f() { ExitProcess(88); }
'@ | New-TestObject other.cpp /GS- /Zl

$data = [IO.File]::ReadAllBytes('entry.obj')
$weak = Get-WeakExternal $data w
foreach ($search in 1, 2) {
    $data[$weak.Aux + 4] = $search
    [IO.File]::WriteAllBytes('entry.obj', $data)
    Invoke-Mold /lib /out:entry.lib entry.obj
    foreach ($file in 'entry.obj', 'entry.lib') {
        Invoke-Mold /entry:f /subsystem:console /out:test.exe $file other.obj kernel32.lib
        Test-ExitCode 42
    }
}
