# Each test runs in its own PowerShell process. Keep inputs and outputs
# together so a failed link can be reproduced in the test directory.
$ErrorActionPreference = 'Stop'
$test = [IO.Path]::GetFileNameWithoutExtension($MyInvocation.ScriptName)
$dir = "out\test\x86_64-pc-windows-msvc\$test"
if (Test-Path -LiteralPath $dir) {
    Remove-Item -LiteralPath $dir -Recurse -Force
}
New-Item -ItemType Directory -Path $dir | Out-Null
Set-Location -LiteralPath $dir
[Environment]::CurrentDirectory = $PWD.Path

function Skip-IfToolMissing([string] $Program) {
    if (!(Get-Command $Program -ErrorAction SilentlyContinue)) {
        Write-Output "$Program unavailable, skipped"
        exit 0
    }
}

# In Windows PowerShell, ErrorActionPreference does not make a native
# program's nonzero exit status an error.
function Invoke-TestTool([string] $Program) {
    & $Program @args
    if ($LASTEXITCODE -ne 0) { throw "$Program $args exited with $LASTEXITCODE" }
}

function New-TestObject([string] $Name) {
    $input | Set-Content -Encoding ASCII -LiteralPath $Name
    Invoke-TestTool cl.exe /nologo /c $Name @args
}

function Invoke-Mold {
    Invoke-TestTool $env:mold /nologo @args
}

# The SDK installs Debugging Tools for Windows separately. Use a private
# symbol path so that CDB reads the PDB produced by this test.
function Invoke-TestCdb([string] $Program, [int] $Expected) {
    $cdb = Get-Command cdb.exe -ErrorAction SilentlyContinue
    if (!$cdb -and $env:WindowsSdkDir) {
        $cdb = Get-Command "$env:WindowsSdkDir\Debuggers\x64\cdb.exe" -ErrorAction SilentlyContinue
    }
    if (!$cdb) {
        Write-Host 'cdb.exe unavailable, skipped'
        exit 0
    }

    $input | Set-Content -Encoding ASCII commands.txt
    $log = & $cdb -lines -y . -srcpath . -cf commands.txt $Program | Out-String
    $status = $LASTEXITCODE
    Write-Host $log
    if ($status -ne $Expected) { throw "debuggee exited with $status, expected $Expected" }
    return $log
}

# Returning from a raw entry point terminates only the initial thread.
# Loader workers can keep the process alive, so call ExitProcess with
# the return value of start(). This lets small tests omit the CRT.
function New-TestExe {
    if (!(Test-Path startup.obj)) {
        @'
__declspec(dllimport) void ExitProcess(unsigned);
int start(void);
void run_test(void) { ExitProcess(start()); }
'@ | New-TestObject startup.c /Zl /GS-
    }
    Invoke-Mold /entry:run_test /subsystem:console /out:test.exe startup.obj kernel32.lib @args
}

function Test-ExitCode([int] $Expected, [string] $Program = '.\test.exe') {
    # A pipeline makes PowerShell wait for GUI programs as well.
    & $Program | Out-Host
    if ($LASTEXITCODE -ne $Expected) {
        throw "$Program exited with $LASTEXITCODE, expected $Expected"
    }
}

function Test-LinkError([string] $Pattern) {
    # Windows PowerShell turns redirected stderr lines into error records.
    $ErrorActionPreference = 'Continue'
    # Stringify the records before formatting so PowerShell does not
    # repeat the first diagnostic in its category and source location.
    $log = & $env:mold /entry:start /subsystem:console /out:bad.exe @args 2>&1 |
        ForEach-Object { "$_" } | Out-String
    $status = $LASTEXITCODE
    Write-Output $log
    if ($status -ne 1) { throw "linker exited with $status, expected 1" }
    if ($log -match 'panicked' -or $log -notmatch $Pattern) { throw "expected $Pattern" }
}

function Test-FileContains([string] $Path, [string] $Text) {
    [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($Path)).Contains($Text)
}
