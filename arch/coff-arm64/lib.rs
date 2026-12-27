//! Instantiate the PE/COFF linker for ARM64.

pub fn link(input: mold_coff::driver::LinkInput) {
    mold_coff::driver::link::<mold_coff::arch::Arm64>(input)
}
