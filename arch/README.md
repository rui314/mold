# Architecture crates

Each subdirectory is a small crate that instantiates the generic ELF,
Mach-O or PE/COFF linker for one target architecture. Separate crates
let Cargo compile the architectures in parallel. Instantiating all
targets in one crate leaves a long serial compilation step. A directory
is named after its crate without the `mold-` prefix, e.g. `elf-x86_64`
holds `mold-elf-x86_64`.

The [command-line driver](../cli/) selects an entry point according
to the input format and target. The target-specific code lives with
the rest of each linker.

* [ELF](../elf/) has one module per target in [elf/arch](../elf/arch/).
* [Mach-O](../macho/) supports [arm64](../macho/arm64.rs) and
  [x86-64](../macho/x86_64.rs).
* [PE/COFF](../coff/) supports [x86-64](../coff/x86_64.rs).
