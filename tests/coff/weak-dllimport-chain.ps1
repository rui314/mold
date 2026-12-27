. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# f is an alias for a weak reference to w. Once we know what w means
# in this object we can resolve the local import __imp_f.
@"
.weak ${prefix}f
.set ${prefix}f, ${prefix}w
.weak ${prefix}w
.set ${prefix}w, ${prefix}g
.globl ${prefix}g
${prefix}g:
#ifdef __aarch64__
    mov w0, #42
#else
    movl `$42, %eax
#endif
    ret
"@ | Set-Content -Encoding ASCII weak.S
Invoke-TestTool clang.exe --target=$env:TRIPLE -c weak.S -o weak.obj
'__declspec(dllimport) int f(void); int start(void) { return f(); }' |
    New-TestObject main.c /GS- /Zl
'int w(void) { return 17; }' | New-TestObject def.c /GS- /Zl

Invoke-Mold /lib /out:def.lib def.obj

# Extracting this member would introduce an undefined /include.
@'
#pragma comment(linker, "/include:unused")
int other(void) { return 88; }
'@ | New-TestObject other.c /GS- /Zl
Invoke-Mold /lib /out:other.lib other.obj

# Change w from SEARCH_ALIAS to SEARCH_NOLIBRARY or SEARCH_LIBRARY.
$data = [IO.File]::ReadAllBytes('weak.obj')
$weak = Get-WeakExternal $data "${prefix}w"
foreach ($search in 1, 2) {
    $data[$weak.Aux + 4] = $search
    [IO.File]::WriteAllBytes('weak.obj', $data)
    New-TestExe main.obj weak.obj '/opt:ref,icf'
    Test-ExitCode 42
    New-TestExe main.obj weak.obj /alternatename:${prefix}w=${prefix}missing '/opt:ref,icf'
    Test-ExitCode 42
    New-TestExe main.obj weak.obj other.lib /alternatename:${prefix}w=${prefix}other
    Test-ExitCode 42
    New-TestExe main.obj weak.obj def.obj '/opt:ref,icf'
    Test-ExitCode 17

    # A reference to f must not turn w into an ordinary undefined
    # symbol when searching def.lib. Its own search type still applies.
    New-TestExe main.obj weak.obj def.lib '/opt:ref,icf'
    if ($search -eq 1) { Test-ExitCode 42 } else { Test-ExitCode 17 }
}
