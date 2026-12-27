//! Instantiate the PE/COFF linker for x86-64.

pub fn link(input: mold_coff::driver::LinkInput) {
    mold_coff::driver::link::<mold_coff::arch::X86_64>(input)
}
