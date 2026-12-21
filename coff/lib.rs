//! A high-performance PE/COFF linker.

pub mod arch;
pub mod chunks;
pub mod cmdline;
pub mod coff;
mod coff_consts;
pub mod exports;
pub mod lto;
pub mod pdb;
pub mod resources;
mod x86_64;
