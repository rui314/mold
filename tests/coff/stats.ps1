. "$PSScriptRoot/common.ps1"

'int f(void); __declspec(dllexport) int g(void) { return f(); }' | New-TestObject g.c /Zl /GS-
'int f(void) { return 42; }' | New-TestObject f.c /Zl /GS-
'int unused(void) { return 0; }' | New-TestObject unused.c /Zl /GS-
Invoke-TestTool lib.exe /nologo /out:helpers.lib f.obj unused.obj

# Both archive members contribute to the input counts. Only one is extracted.
$log = Invoke-Mold /dll /noentry /out:g.dll /nodefaultlib /stats g.obj helpers.lib
$stats = @{}
foreach ($line in $log) {
    if ($line -match '^\s*(\w+)=(\d+)$') { $stats[$Matches[1]] = [long]$Matches[2] }
}
if ($stats.input_files -ne 3 -or $stats.selected_files -ne 2) { throw "wrong file counts: $log" }
if (!$stats.live_sections -or $stats.live_sections -gt $stats.selected_sections -or
    $stats.selected_sections -ge $stats.input_sections) { throw "wrong section counts: $log" }
if (!$stats.relocations) { throw "missing relocations: $log" }

'__declspec(dllimport) int g(void); int start(void) { return g(); }' | New-TestObject main.c /Zl /GS-
New-TestExe main.obj g.lib
Test-ExitCode 42
