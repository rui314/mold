. "$PSScriptRoot/common.ps1"

# The last name is defined in a lazy archive member. A chain of more
# than 256 aliases must reach it in either order of the directives.
'int x0(void); int start(void) { return x0(); }' | New-TestObject main.c /Zl /GS-
'int x300(void) { return 42; }' | New-TestObject end.c /Zl /GS-
Invoke-Mold /lib /out:end.lib end.obj

$chain = foreach ($i in 0..299) { "/alternatename:${prefix}x$i=${prefix}x$($i + 1)" }
foreach ($threads in 1, 4) {
    $chain | Set-Content -Encoding ASCII chain.rsp
    New-TestExe main.obj end.lib '@chain.rsp' "/threads:$threads"
    Test-ExitCode 42
    [Array]::Reverse($chain)
}

# Now replace the definition with a cycle partway down the same chain.
($chain + "/alternatename:${prefix}x300=${prefix}x137") | Set-Content -Encoding ASCII cycle.rsp
Test-LinkError "cyclic alias for ${prefix}x0" main.obj '@cycle.rsp'
