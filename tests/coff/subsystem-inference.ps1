. "$PSScriptRoot/common.ps1"

function Test-Subsystem([string] $Path, [int] $Expected) {
    $image = [IO.File]::ReadAllBytes($Path)
    $opt = [BitConverter]::ToInt32($image, 0x3c) + 24
    $actual = [BitConverter]::ToUInt16($image, $opt + 68)
    if ($actual -ne $Expected) { throw "$Path has subsystem $actual, expected $Expected" }
}

# The user's main function determines the subsystem even when /entry
# bypasses the CRT. A console main wins if both kinds are present.
@'
void WinMain(void) {}
void start(void) {}
'@ | New-TestObject gui.c /Zl /GS-
'int main(void) { return 0; }' | New-TestObject console.c /Zl /GS-
Invoke-Mold /entry:start /out:gui.exe gui.obj
Test-Subsystem gui.exe 2
Invoke-Mold /entry:start /out:both.exe gui.obj console.obj
Test-Subsystem both.exe 3

# DLLs default to GUI regardless of the functions in them.
Invoke-Mold /dll /noentry /out:gui.dll console.obj
Test-Subsystem gui.dll 2
Invoke-Mold /dll /noentry /subsystem:console /out:console.dll console.obj
Test-Subsystem console.dll 3
