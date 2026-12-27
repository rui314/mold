. "$PSScriptRoot/common.ps1"

# The first member in the archive has a cycle but is reached one step
# later. Diagnose that member in either order of the initial references.
'int x(void); int first(void) { return x(); }' | New-TestObject first.c /Zl /GS-
'int y(void); int second(void) { return y(); }' | New-TestObject second.c /Zl /GS-
'int first(void); int relay(void) { return first(); }' | New-TestObject relay.c /Zl /GS-
'int start(void) { return 42; }' | New-TestObject main.c /Zl /GS-
# mold /lib, like lib.exe, writes these objects in reverse order.
Invoke-Mold /lib /out:a.lib relay.obj second.obj first.obj

$cycles = @("/alternatename:${prefix}x=${prefix}x", "/alternatename:${prefix}y=${prefix}y")
Test-LinkError "cyclic alias for ${prefix}x" main.obj a.lib @cycles /include:${prefix}relay /include:${prefix}second /threads:1
Test-LinkError "cyclic alias for ${prefix}x" main.obj a.lib @cycles /include:${prefix}second /include:${prefix}relay /threads:4
