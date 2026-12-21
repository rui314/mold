. "$PSScriptRoot/common.ps1"

foreach ($tool in 'clang.exe', 'llvm-lib.exe') {
    if (!(Get-Command $tool -ErrorAction SilentlyContinue)) {
        Write-Output "$tool unavailable, skipped"
        exit 0
    }
}

# A bitcode reference extracts a second bitcode module from an archive.
'int answer(int n) { return n + 40; }' | Set-Content -Encoding ASCII f.c
'int answer(int); int start(void) { return answer(2); }' | Set-Content -Encoding ASCII g.c

foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /O2 /c "/clang:-flto=$mode" f.c g.c
    foreach ($file in 'f.obj', 'g.obj') {
        $magic = [BitConverter]::ToString([IO.File]::ReadAllBytes($file), 0, 4)
        if ($magic -ne '42-43-C0-DE') { throw "$file is not LLVM bitcode" }
    }
    Invoke-TestTool llvm-lib.exe /nologo /out:answer.lib f.obj
    New-TestExe g.obj answer.lib
    Test-ExitCode 42

    # The call and addition should have become mov eax, 42 and ret.
    $code = [BitConverter]::ToString([IO.File]::ReadAllBytes('test.exe'))
    if (!$code.Contains('B8-2A-00-00-00-C3')) { throw "$mode LTO did not inline answer" }
}
