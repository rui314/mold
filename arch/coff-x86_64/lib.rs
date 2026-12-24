//! Instantiate the PE/COFF linker for x86-64.

pub fn link(argv: Vec<std::ffi::OsString>) {
    mold_coff::driver::link::<mold_coff::arch::X86_64>(argv)
}

/// Link with the GNU/MinGW command line frontend.
pub fn link_mingw(argv: Vec<std::ffi::OsString>) {
    mold_coff::driver::link_mingw::<mold_coff::arch::X86_64>(argv)
}
