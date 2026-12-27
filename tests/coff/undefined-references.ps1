. "$PSScriptRoot/common.ps1"

# An /include and five live calls to the same symbol should produce
# one diagnostic with the first three locations in input order.
'int missing(void); int start(void) { return missing(); }' | New-TestObject a.c /Zl /GS-
foreach ($name in 'b', 'c', 'd', 'e') {
    "int missing(void); int $name(void) { return missing(); }" | New-TestObject "$name.c" /Zl /GS-
}

foreach ($threads in 1, 4) {
    $log = Test-LinkError "undefined symbol: ${prefix}missing" a.obj c.obj b.obj d.obj e.obj /include:${prefix}missing /opt:noref "/threads:$threads"
    $refs = [regex]::Matches($log, 'referenced by (\w+\.obj)')
    $names = foreach ($ref in $refs) { $ref.Groups[1].Value }
    if (($names -join ' ') -ne 'a.obj c.obj b.obj' -or
        $log -notmatch 'referenced 2 more times' -or
        [regex]::Matches($log, "undefined symbol: ${prefix}missing").Count -ne 1) { throw $log }
}
