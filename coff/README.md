# PE/COFF linker

The first target is x86-64 Windows with the MSVC ABI. The driver accepts
the link.exe command line. Invoke it as `mold-link.exe`, `link.exe` or
`mold --coff`. The Cargo feature is `coff-x86_64`.

## Design

As in mold's ELF linker, the driver runs one pass at a time. Within a
pass, files, symbols and sections are processed in parallel. Input order
decides ties, independently of the order in which workers finish.

The archive reader sees ordinary objects, short import records and LLVM
bitcode as distinct kinds of member. The linker gathers symbol names
before choosing definitions and following references from the roots.
Only a live member can contribute linker directives. A default library
can introduce more directives, so input discovery can take several rounds.
The linker synthesizes the import tables and thunks for short imports.

CodeView and PDB generation are part of a full link. Incremental linking,
incremental PDB updates and ARM64 are outside the initial scope.

## Validation plan

* Build the first COFF-enabled executable with the system toolchain.
* Use that executable to link mold on Windows, then use the result to
  link it again. Verify both generations by running real linker jobs.
* Test PDB symbol and source lookup and cross-module optimization of
  LLVM bitcode independently of the self-link.
* Run the COFF integration tests with MSVC and test cross-linking on Linux.
  Keep the existing ELF and Mach-O tests passing.
