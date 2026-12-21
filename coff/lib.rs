//! A high-performance PE/COFF linker.

pub mod arch;
pub mod chunks;
pub mod cmdline;
pub mod coff;
mod coff_consts;
pub mod context;
pub mod driver;
pub mod exports;
pub mod gc_sections;
pub mod icf;
pub mod input_files;
pub mod input_sections;
pub mod lto;
pub mod passes;
pub mod pdb;
pub mod reader;
pub mod resources;
pub mod symbol;
pub mod writer;
mod x86_64;
