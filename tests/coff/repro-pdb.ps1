. "$PSScriptRoot/common.ps1"

# The compiler PDB has an absolute name embedded in main.obj. In
# particular, it need not be adjacent to the object or the output PDB.
New-Item -ItemType Directory types, obj, bin | Out-Null
@'
struct Pair { int a, b; };
int main(void) { struct Pair p = { 12, 30 }; return p.a + p.b; }
'@ | New-TestObject main.c /MD /Zi /Fdtypes/compiler.pdb /Foobj/main.obj
'<AutoVisualizer xmlns="http://schemas.microsoft.com/vstudio/debugger/natvis/2010"/>' |
    Set-Content -Encoding ASCII obj/test.natvis
Invoke-Mold /repro /wx /debug /out:bin/test.exe /pdb:bin/app.pdb /natvis:obj/test.natvis obj/main.obj
Invoke-TestTool tar.exe -xf bin/test.exe.repro.tar
Remove-Item obj, types, bin -Recurse -Force

Set-Location test.exe.repro
Invoke-Mold '@response.txt'
Test-ExitCode 42
if (!(Test-FileContains "$PWD\app.pdb" 'Pair')) { throw 'missing compiler type' }
if (!(Test-FileContains "$PWD\app.pdb" 'AutoVisualizer')) { throw 'missing visualizer' }
