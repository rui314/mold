. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# LTO follows /include roots before code generation. The local fallback
# for w must be visible then, or /alternatename:w=f would form a cycle.
@"
.weak ${prefix}f
.set ${prefix}f, ${prefix}w
.weak ${prefix}w
.set ${prefix}w, ${prefix}g
"@ | Set-Content -Encoding ASCII alias.s
Invoke-TestTool clang.exe --target=$env:TRIPLE -c alias.s -o alias.obj
'int f(void); int start(void) { return f(); }' | New-TestObject main.c /GS- /Zl
'int g(void) { return 42; }' | Set-Content -Encoding ASCII def.c

$data = [IO.File]::ReadAllBytes('alias.obj')
$weak = Get-WeakExternal $data "${prefix}w"
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /Zl /GS- /O2 /c "/clang:-flto=$mode" def.c
    foreach ($search in 1, 2) {
        $data[$weak.Aux + 4] = $search
        [IO.File]::WriteAllBytes('alias.obj', $data)
        New-TestExe main.obj def.obj alias.obj /alternatename:${prefix}w=${prefix}f /include:${prefix}f
        Test-ExitCode 42
    }
}
