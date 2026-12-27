//! Instantiate the PE/COFF linker for 32-bit x86.

pub fn link(input: mold_coff::driver::LinkInput) {
    mold_coff::driver::link::<mold_coff::arch::I386>(input)
}
