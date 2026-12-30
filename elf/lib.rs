//! A high-performance ELF linker.

pub mod arch;
pub(crate) mod chunks;
pub(crate) mod cmdline;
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
pub(crate) mod lto;
pub(crate) mod mapfile;
mod offset_binding;
pub(crate) mod passes;
pub(crate) mod reader;
pub(crate) mod relocatable;
pub mod run;
pub(crate) mod shrink_sections;
pub(crate) mod symbol;
pub(crate) mod thunks;
pub(crate) mod tls;
