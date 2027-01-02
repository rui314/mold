# Linking Windows programs with mold

mold supports x86, x86-64 and ARM64 Windows programs. `mold-link.exe`
replaces Microsoft's `link.exe`. Use `mold-lib.exe` to create static
libraries for `mold-link.exe`.

To install mold, extract the Windows ZIP from the
[GitHub release](https://github.com/rui314/mold/releases) and add its
`bin` directory to your `PATH`.

To build from source, open a Developer PowerShell at the root of the
mold repository and run the following commands.

```powershell
cargo build --release
Copy-Item target\release\mold.exe ~\.cargo\bin\mold-link.exe
Copy-Item target\release\mold-launcher.exe ~\.cargo\bin\mold.exe
Copy-Item target\release\mold-launcher.exe ~\.cargo\bin\ld.mold.exe
Copy-Item target\release\mold-launcher.exe ~\.cargo\bin\mold-lib.exe
```

To compile and link `hello.c` with debug information, run

```powershell
cl /c /Z7 hello.c
mold-link /debug hello.obj
```

This creates `hello.exe` and `hello.pdb`. Run `mold-link /?` for a list
of supported options.

`mold-link` infers the target from standalone object files. When
linking only libraries or creating an import library from a `.def`
file, specify `/machine:x86`, `/machine:x64` or `/machine:arm64`. The
same requirement applies to `mold-lib /def`.

Support for 32-bit x86 and ARM64 is experimental. You can use the same
`mold-link.exe` for all three targets. To build a 32-bit program on
x64 Windows, run the commands above in an x86 developer shell so that
`cl.exe` and the SDK libraries target x86.

## Static libraries

`mold-lib.exe` and `mold-link.exe /lib` create the same archives.
Use `/llvmlibthin` to store paths to the original object files, which
must remain available until the final link.

mold reads archive members directly, so `mold-lib.exe` omits the symbol
index. Use `lib.exe` or `llvm-lib.exe` for static libraries that need
an index for other linkers. Import libraries generated from a DLL or
a `.def` file still contain the index.

## MinGW-w64

The experimental GNU linker frontend supports i386, x86-64 and ARM64 MinGW-w64.
In the MSYS2 UCRT64 shell, make sure the directory containing `ld.mold.exe`
is on your `PATH` and pass `-fuse-ld=mold` to GCC.

```sh
gcc -fuse-ld=mold hello.c -o hello.exe
./hello.exe
```

The same option works with `g++`. You can link against GNU or Microsoft
import libraries or use a DLL directly. If `-lfoo` finds no library,
it tries `libfoo.dll` and `foo.dll`. Pass `--dll-search-prefix=prefix-`
to try `prefix-foo.dll` first. `-Bstatic` disables DLL lookup.

On ARM64, pass `-Wl,-m,arm64pe` if the compiler driver omits the PE
emulation. Declare data imported from a DLL with `__declspec(dllimport)`.
The MinGW runtime cannot fix up direct ARM64 instruction references
to imported data.

When building a DLL, pass `-Wl,--out-implib,libfoo.dll.a` to write an
import library. Use `--exclude-symbols`, `--exclude-libs` or
`--version-script` to filter automatic exports.
To save the final export list and assigned ordinals, pass
`-Wl,--output-def,foo.def`.

MinGW links preserve DWARF information from objects compiled with `-g`
unless you pass `-s` or `-Wl,-S`. For CodeView debug information, compile
with `-gcodeview` and link with `-Wl,--pdb=foo.pdb`. Use `--build-id` to
include a CodeView GUID without a PDB. The `md5` and `sha1` styles both
use the same 16-byte content hash as the PDB writer.

For GCC LTO, use `-flto` both when compiling and when linking.
GCC supplies the linker plugin. Use `gcc-ar` to create archives
containing LTO objects. General GNU linker scripts are unsupported.

To run the MinGW tests, install `mingw-w64-ucrt-x86_64-gcc` in MSYS2.
In Developer PowerShell, keep the MSVC tools ahead of MSYS2's
`link.exe` on the search path.

```powershell
$vc = Split-Path (Get-Command link.exe).Source
$env:PATH = "$vc;C:\msys64\ucrt64\bin;C:\msys64\usr\bin;$env:PATH"
cargo test --test integration -- --triple x86_64-w64-mingw32
```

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

## Link-time optimization

For LLVM Full LTO or ThinLTO, add your compiler's LLVM `bin` directory
to `PATH` or set `MOLD_LTO_LIBRARY` to the full path to its `LTO.dll`.
`mold-lib.exe` can archive bitcode without loading LLVM. mold does not
support Microsoft's `/GL` format.
