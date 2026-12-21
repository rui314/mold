. "$PSScriptRoot/common.ps1"

if (!(Get-Command clang.exe -ErrorAction SilentlyContinue)) {
    Write-Output 'clang.exe unavailable, skipped'
    exit 0
}

# Vary both the linker and LLVM worker counts. For ThinLTO compare
# uncached code generation with an empty cache and then a warm cache.
'__declspec(noinline) int add(int x) { return x + 2; }' | Set-Content -Encoding ASCII add.c
'int add(int); int start(void) { return add(40); }' | Set-Content -Encoding ASCII main.c
foreach ($mode in 'full', 'thin') {
    Invoke-TestTool clang.exe --driver-mode=cl /nologo /GS- /Zl /Z7 /O2 /c "/clang:-flto=$mode" main.c add.c
    $expected = @{}
    foreach ($n in 1, 4, 2) {
        if (Test-Path test.exe) { Remove-Item test.exe, test.pdb, test.map }
        $flags = @('/debug', '/map:test.map', "/threads:$n", "/opt:lldltojobs=$n")
        if ($mode -eq 'thin' -and $n -ne 1) { $flags += '/lldltocache:cache' }
        New-TestExe main.obj add.obj @flags
        Test-ExitCode 42
        if ($mode -eq 'thin' -and $n -eq 4 -and !(Get-ChildItem -File cache/llvmcache-*)) {
            throw 'ThinLTO did not populate the cache'
        }
        foreach ($file in 'test.exe', 'test.pdb', 'test.map') {
            $hash = (Get-FileHash $file).Hash
            if ($n -eq 1) { $expected[$file] = $hash }
            if ($hash -ne $expected[$file]) { throw "$mode LTO changed $file with $n threads" }
        }
    }
}
