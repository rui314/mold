//! Instantiate the PE/COFF linker for x86-64.

pub fn link(argv: Vec<std::ffi::OsString>, mingw: bool) {
    mold_coff::driver::link::<mold_coff::arch::X86_64>(argv, mingw)
}
