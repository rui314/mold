. "$PSScriptRoot/common.ps1"

Skip-IfToolMissing clang.exe

# ThinLTO may emit only the first definition. Reserve enough space for
# the largest tentative definition, even when it was the second input.
'int value[1]; int start(void) { return value[0]; }' | Set-Content -Encoding Ascii small.c
'int value[32];' | Set-Content -Encoding Ascii large.c
Invoke-TestTool clang.exe --driver-mode=cl /nologo /c /Zl /GS- /O2 /clang:-fcommon /clang:-flto=thin small.c large.c
Invoke-Mold /entry:start /subsystem:console /out:test.exe /map:test.map small.obj large.obj
if ((Get-Content -Raw test.map) -notmatch '\s00000080H\s+\.data\s') {
    throw 'expected 128 bytes for value'
}
