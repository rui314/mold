. "$PSScriptRoot/common.ps1"

# The librarian uses the same thread pool and timers as image links.
'int f(void) { return 42; }' | New-TestObject f.c /Zl /GS-
"LIBRARY f
EXPORTS f" | Set-Content -Encoding ASCII f.def
$log = Invoke-Mold /lib /threads:1 /time /out:f.lib f.obj | Out-String
if ($log -notmatch 'write_archive') { throw "missing archive timer $log" }
$log = Invoke-Mold /lib /threads:1 /time /machine:$machine /out:i.lib /def:f.def | Out-String
if ($log -notmatch 'write_import_library') { throw "missing import library timer $log" }
