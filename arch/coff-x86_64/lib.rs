//! Instantiate the PE/COFF linker for x86-64.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};

pub use mold_coff::mold_lib::main as lib;
use mold_coff::{arch::X86_64, driver};

pub fn link(argv: &[OsString]) {
    driver::link::<X86_64>(argv)
}

pub fn link_mingw(argv: Vec<Cow<'_, OsStr>>) {
    driver::link_mingw::<X86_64>(argv)
}
