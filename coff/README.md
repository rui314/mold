# Linking Windows programs with mold

The PE/COFF linker targets x86-64 Windows and the MSVC ABI. It is included
in the default build. Run the following commands in a Developer PowerShell
with the x64 compiler and Windows SDK on the search path.

```powershell
cargo build --locked --release -p mold
$mold = (Resolve-Path .\target\release\mold.exe).Path
& $mold --coff /?
```

You can pass object files and libraries to mold just as you would to
link.exe. For example, the following program uses the dynamic CRT and
produces a PDB containing the debug information from the object file.

```powershell
@'
#include <stdio.h>
int main(void) { puts("Hello, world!"); }
'@ | Set-Content -Encoding ASCII hello.c

cl.exe /nologo /c /MD /Z7 hello.c
& $mold --coff /out:hello.exe /debug hello.obj
.\hello.exe
```

The driver also selects PE/COFF when invoked as `mold-link.exe` or
`link.exe`. This lets you select it for a single build without changing
the system toolchain. To use it for the final link of a Rust binary, run
the following in the binary's Cargo project.

```powershell
$link = Join-Path (Split-Path $mold) 'mold-link.exe'
Copy-Item $mold $link
cargo rustc -- -C "linker=$link" -C linker-flavor=msvc
```

## MSBuild and CMake

MSBuild uses separate commands for linking and creating static libraries.
Copy the same executable to `mold-link.exe` and `mold-lib.exe` in a
directory of your choice. The latter name selects `/lib` automatically.
You can then override both commands for one build of a Visual Studio
project.

```powershell
$tools = Split-Path $mold
Copy-Item $mold "$tools\mold-link.exe"
Copy-Item $mold "$tools\mold-lib.exe"
msbuild.exe app.vcxproj /p:Platform=x64 /p:Configuration=Release `
    "/p:LinkToolPath=$tools" /p:LinkToolExe=mold-link.exe `
    "/p:LibToolPath=$tools" /p:LibToolExe=mold-lib.exe
```

For CMake with Ninja, select the tools when configuring the build tree.

```powershell
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=RelWithDebInfo `
    "-DCMAKE_LINKER=$tools\mold-link.exe" "-DCMAKE_AR=$tools\mold-lib.exe"
cmake --build build
```

## Libraries

Use `/dll` to build a DLL. mold writes its import library alongside the
DLL unless you specify `/implib:FILE` or `/noimplib`. A module definition
file by itself, as in `mold --coff /def:example.def /out:example.lib`,
produces just an import library.

To create a static library, use
`mold --coff /lib /out:example.lib a.obj b.obj`. Adding `/llvmlibthin`
creates a thin archive that refers to the object files by path. Keep
those files in place when linking a client.

## Debug information and LTO

`/debug` writes a complete PDB. mold reads CodeView records from objects
compiled with `/Z7` and from the compiler PDBs referenced by `/Zi` objects.
Keep those compiler PDBs available until the link finishes. `/pdb:FILE`
chooses the output file and `/pdbaltpath:%_PDB%` records just its basename
in the executable.

For LLVM Full LTO or ThinLTO, put the compiler's LLVM bin directory on
`PATH` or set `MOLD_LTO_LIBRARY` to the full path of `LTO.dll`. This is
particularly important when linking Rust and Clang bitcode from different
toolchain installations. The LLVM library must understand the bitcode
written by both compilers. For example, to use ThinLTO for the C program
above, run

```powershell
clang-cl.exe /nologo /c /MD /O2 /clang:-flto=thin hello.c
& $mold --coff /out:hello.exe hello.obj
.\hello.exe
```

mold recognizes LLVM bitcode in ordinary inputs and archive members.
LLVM optimizes selected modules and returns native objects to mold. mold
performs symbol resolution, layout and relocation and writes the final
image. A call introduced by LLVM can pull in a new archive member.
If that member needs a function LLVM internalized, mold asks LLVM to
emit the function and repeats archive extraction.

Microsoft's proprietary `/GL` intermediate representation is
outside the scope of this linker.

## Reproducible links

For fixed inputs and paths the output is independent of the number
of workers. The PE timestamp defaults to zero. Use `/timestamp:N` to
set it explicitly. The PDB identifier depends on the image and all
the PDB streams, including source paths and embedded visualizers.

When comparing links in different directories, remember that the
executable normally records the absolute path to the PDB. Use
`/pdbaltpath:%_PDB%` to record its basename. This option does not
rewrite paths in the debug information itself. Keep compiler paths
and the LLVM version fixed when comparing builds with LTO.

## Saving a link for replay

Add `/repro` to save the inputs, the expanded command line and the
linker version in `<output>.repro.tar`. For example, to capture the
link of hello.exe, run

```powershell
& $mold --coff /repro /out:hello.exe hello.obj
```

Copy the tar file to another machine and run the following commands
from a shell on Linux. The same response file also works on Windows.

```sh
tar xf hello.exe.repro.tar
cd hello.exe.repro
mold --coff @response.txt
```

The archive includes libraries found through `LIB` and `/defaultlib`,
the objects referenced by thin archives and compiler PDBs used by
the link. It can contain private code and build paths. Review the
contents before sharing it. The replay uses the archived search paths
and writes outputs in the current directory. Paths embedded in a PDB
or library can therefore change. LLVM bitcode still requires a matching
LLVM library. Merging manifests with `/manifestinput` requires `mt.exe`
on Windows or `llvm-mt` on Linux.

## Tests

The native tests in [tests/coff](../tests/coff) compile, link and run
programs under Windows. Each PowerShell script covers one feature or
regression. The Cargo test runner supplies a private working directory,
runs the scripts in parallel and reports failures. Pass a name after
`--` to select a subset. The DIA SDK and LLVM tools enable additional
debugger and LTO checks. With Debugging Tools for Windows installed,
the CDB test sets a source breakpoint in a running program, reads a
local variable and checks the call stack using only the linked PDB.

```powershell
cargo test --locked -p mold-coff --lib
cargo test --locked -p mold --test integration
cargo test --locked -p mold --test integration -- delay-load
cargo test --locked -p mold --test integration -- cdb
.\tests\coff-self-link.ps1 -Release -AllTargets
```

[The self-link test](../tests/coff-self-link.ps1) builds a first linker
with the host toolchain. It then tells rustc to use that executable to
link mold and repeats the link with the result. It keeps paths and flags
identical and compares the executables and PDBs byte for byte. Use
`-NoPdb` to link both generations with `/debug:none` and check that
neither produces a PDB.

The test uses the third generation to link and run a new Rust program.
Each link must produce a fresh map using mold's `--map=FILE` option.
Omitting `-AllTargets` restricts the build to the x86-64 ELF,
Mach-O and PE/COFF backends.

To exercise ThinLTO on mold itself, set `MOLD_LTO_LIBRARY` to a library
compatible with the LLVM version shown by `rustc -vV`, then run
`./tests/coff-self-link.ps1 -Release -ThinLTO`. The script checks both
link maps for symbols from LLVM-generated objects.

## Implementation

Like the ELF linker, the COFF driver runs a sequence of parallel passes.
Input order breaks ties independently of the order in which workers finish.

* Read the symbol tables of objects and archive members in parallel.
  Partition names by hash. Each partition owns all occurrences of its
  names and writes their IDs directly into the slots used by relocations.
  The same partition selects definitions without per-symbol locks.
* Start from explicit inputs, the entry point, exports and `/include`
  symbols. Search archives in input order. A larger COMMON in a later
  library cannot pull in its member by size alone. Compare sizes only
  among selected definitions and allocate the winner in its defining
  file as an ordinary input section.
* Process linker directives only in selected files. A new `/defaultlib`
  can supply a definition for a name with an `/alternatename` fallback.
  Follow direct references before extracting members for fallbacks.
  A weak external can supply a fallback private to the referencing
  object. Only a `SEARCH_ALIAS` record defines an alias for other files.
* Treat short import records as declarations of symbols supplied by a DLL.
  Defer their selection until the ordinary archive members are known.
  Synthesize the import directory, address tables and thunks directly.
  If an object refers to a descriptor or table terminator by name, bind
  the symbol to its address in the synthesized table.
* Select COMDATs and their associated sections. MSVC emits different
  copies of a virtual function table with and without RTTI. Prefer the
  `LARGEST` copy with RTTI over an `ANY` copy. Compare sizes only between
  `LARGEST` copies.
* Trace live relocations with worker-local stacks. Fold identical
  sections with the same parallel graph algorithm as ELF. Include
  edges from a function to its associated COMDATs so that differences
  in unwind records also distinguish the functions.
* Order section contributions by name, including the suffix after `$`.
  Assign file offsets and virtual addresses, then apply relocations and
  write the PE image. Build PDB streams from the selected objects and
  use the same identifier in the PDB and the image's CodeView record.

When merging into an existing section with `/merge:FROM=TO`, mold keeps
the permissions of the destination. Use `/section:TO,ER` if you move code
into a read-only section that also needs execute permission.

`/threads:N` controls parallelism. `/time` (also spelled `--perf`)
reports the cost of each pass. `/verbose` shows which archive members
were selected.

Use `/stats` to see how much work goes into a link. The input counts
include all archive members read and any objects generated by LTO.
`symbol_records` includes auxiliary records. `selected_sections` counts
sections retained after archive extraction and COMDAT selection, including
metadata. `live_sections` and `relocations` count input sections and
relocation records that contribute to the image after GC and ICF.
`icf_eligibles` and `icf_eliminated` count candidates and folded sections.
`icf_round` counts convergence checks. Each check follows three
propagation steps.

## Scope

Every invocation performs a full link, even when a build system passes
`/incremental`. PDBs are rebuilt in full. ARM64 and 32-bit PE targets
are unsupported. The command line covers a subset of link.exe options.
`/manifestinput` uses the Windows SDK's `mt.exe` to merge XML manifests.
