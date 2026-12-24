# Linking Windows programs with mold

mold supports the Windows/x86-64 target. `mold-link.exe` and
`mold-lib.exe` are drop-in replacements for Microsoft's `link.exe` and
`lib.exe`, respectively.

To install mold, open an x64 Developer PowerShell at the root of the
mold repository and run the following commands.

```powershell
cargo build --release
Copy-Item target\release\mold.exe ~\.cargo\bin\mold-link.exe
Copy-Item target\release\mold.exe ~\.cargo\bin\mold-lib.exe
```

To compile and link `hello.c` with debug information, run

```powershell
cl /c /Z7 hello.c
mold-link /debug hello.obj
```

This creates `hello.exe` and `hello.pdb`. Run `mold-link /?` for a list
of supported options.

## Using mold with build systems

### MSBuild

```powershell
msbuild app.vcxproj /p:LinkToolExe=mold-link.exe /p:LibToolExe=mold-lib.exe /p:WholeProgramOptimization=false
```

### CMake

With a Visual Studio generator, pass the same MSBuild options after
`cmake --build build --`. With Ninja or Makefiles, select the tools
when configuring the build.

```powershell
cmake -S . -B build -DCMAKE_LINKER=mold-link.exe -DCMAKE_AR=mold-lib.exe
cmake --build build
```

### Cargo

```powershell
cargo rustc -- -C linker=mold-link.exe
```

## Using mold with MinGW

The same binary also accepts the GNU ld command line used by MinGW
compiler drivers. The frontend is selected by the name it is invoked
with or by a `-m i386pep` emulation argument, which is how the
drivers invoke it:

```console
$ x86_64-w64-mingw32-gcc -fuse-ld=mold -o hello.exe hello.c
$ x86_64-w64-mingw32-gcc -B/path/to/mold-dir/ -o hello.exe hello.c
$ x86_64-w64-mingw32-clang -fuse-ld=mold -o hello.exe hello.c
```

For `-fuse-ld=mold`, GCC and Clang look for a program named
`ld.mold` — in a directory on `PATH`, in a `-B` directory, or in the
target's bin directory (for example
`/usr/x86_64-w64-mingw32/bin/ld.mold` on Debian/Arch). With `-B`, a
symlink named after the target triple also works, e.g.
`x86_64-w64-mingw32-ld` pointing at the mold binary. A symlink named
`x86_64-w64-mingw32-ld.mold` works for direct invocation.

CMake's `LINKER_TYPE=MOLD` passes `-fuse-ld=mold` to the compiler
driver, so it needs the same `ld.mold` symlink:

```console
cmake -S . -B build -DCMAKE_C_COMPILER=x86_64-w64-mingw32-gcc \
      -DCMAKE_LINKER_TYPE=MOLD
cmake --build build
```

One caveat: CMake's Windows-GNU platform module only declares the
BFD and LLD linker types, so with a toolchain that sets
`CMAKE_SYSTEM_NAME=Windows` (such as the one used by
`x86_64-w64-mingw32-cmake`) CMake rejects `LINKER_TYPE=MOLD`
outright. Pre-seeding the variables that module would define
works around that:

```console
x86_64-w64-mingw32-cmake -S . -B build -DCMAKE_LINKER_TYPE=MOLD \
    -DCMAKE_C_USING_LINKER_MOLD=-fuse-ld=mold \
    -DCMAKE_CXX_USING_LINKER_MOLD=-fuse-ld=mold
```

The frontend accepts the options MinGW drivers and build systems
pass, including `-o`, `-shared`, `-L`/`-l` library search,
`--gc-sections`, `-Wl,--out-implib`, `--output-def`,
`--export-all-symbols`, `--whole-archive`, and the PE emulation
options (`--subsystem`, `--image-base`, `--stack`, `--heap`, the
`--[disable-]nxcompat` family, and version numbers). Defaults
follow GNU ld where they differ from `link.exe`: section GC is off
unless `--gc-sections` is given, no import library is written
unless `--out-implib` is given, and auto-import of DLL data with
runtime pseudo-relocations is on, so programs that use imported
variables such as `std::cout` without `__declspec(dllimport)` link
and run correctly. Import libraries in GNU (.a) format are read
directly.

Only x86-64 (`i386pep`) is supported; the 32-bit `i386pe` emulation
is rejected. GCC's LTO plugin objects are not supported (use LLVM
LTO through the MSVC frontend), and linker scripts (`-T`) are not
supported. Creating static libraries still uses GNU `ar` from the
MinGW toolchain; archives written by `mold-lib` are readable by
GNU ld.

## Link-time optimization

For LLVM Full LTO or ThinLTO, add LLVM's `bin` directory to your `PATH`
so both tools can find `LTO.dll`. `mold-lib.exe` uses it to index LLVM
bitcode in static libraries. mold does not support Microsoft's `/GL`
format.
