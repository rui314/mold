//! Instantiate the PE/COFF linker for AArch64.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};

use mold_coff::{arch::AArch64, driver};

pub fn link(argv: &[OsString]) {
    driver::link::<AArch64>(argv)
}

pub fn link_mingw(argv: Vec<Cow<'_, OsStr>>) {
    driver::link_mingw::<AArch64>(argv)
}
