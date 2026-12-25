//! A high-performance PE/COFF linker.

mod aarch64;
pub mod arch;
pub(crate) mod archive;
pub(crate) mod chunks;
pub(crate) mod cmdline;
pub mod coff;
mod coff_consts;
pub(crate) mod context;
pub mod driver;
pub(crate) mod exports;
pub(crate) mod gc_sections;
pub(crate) mod gcc_lto;
pub(crate) mod icf;
pub(crate) mod input_files;
pub(crate) mod input_sections;
pub(crate) mod llvm_lto;
pub(crate) mod lto;
mod mingw;
pub(crate) mod passes;
pub(crate) mod pdb;
pub(crate) mod reader;
pub(crate) mod repro;
pub(crate) mod resources;
pub(crate) mod symbol;
pub(crate) mod writer;
mod x86_64;
