//! A high-performance ELF linker.

pub mod arch;
pub(crate) mod chunks;
pub(crate) mod cmdline;
// The driver enables the compactor once the DWARF reader and writer are in place.
#[allow(dead_code)]
mod compact;
pub(crate) mod context;
pub mod driver;
pub mod elf;
mod elf_consts;
pub(crate) mod filetype;
pub(crate) mod gc_sections;
pub(crate) mod gdb_index;
pub(crate) mod icf;
pub(crate) mod input_files;
pub(crate) mod input_sections;
pub(crate) mod linker_script;
#[cfg(not(all(target_os = "windows", target_env = "msvc")))]
pub(crate) mod lto;
#[cfg(all(target_os = "windows", target_env = "msvc"))]
#[path = "lto_win32.rs"]
pub(crate) mod lto;
pub(crate) mod mapfile;
pub(crate) mod passes;
pub(crate) mod reader;
pub(crate) mod relocatable;
pub(crate) mod run;
pub(crate) mod shrink_sections;
pub(crate) mod symbol;
pub(crate) mod thunks;
pub(crate) mod tls;
