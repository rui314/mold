. "$PSScriptRoot/common.ps1"

# Report each later definition against the first in input order, even
# when a worker has already processed the second and third definitions.
'extern int conflict; int start(void) { return conflict; }' | New-TestObject main.c /Zl /GS-
'int conflict = 42;' | New-TestObject a.c /Zl /GS-
'int conflict = 2;' | New-TestObject b.c /Zl /GS-
'int conflict = 3;' | New-TestObject c.c /Zl /GS-

foreach ($threads in 1, 4) {
    $log = Test-LinkError "duplicate symbol: ${prefix}conflict" main.obj a.obj b.obj c.obj "/threads:$threads"
    $defs = [regex]::Matches($log, 'defined in ([abc]\.obj)')
    $names = foreach ($def in $defs) { $def.Groups[1].Value }
    if (($names -join ' ') -ne 'a.obj b.obj a.obj c.obj') {
        throw "incorrect duplicate diagnostics in $log"
    }
}
