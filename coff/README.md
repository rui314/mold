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

## Link-time optimization

For LLVM Full LTO or ThinLTO, add LLVM's `bin` directory to your `PATH`
so both tools can find `LTO.dll`. `mold-lib.exe` uses it to index LLVM
bitcode in static libraries. mold does not support Microsoft's `/GL`
format.
