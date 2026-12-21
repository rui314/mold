//! Link-time optimization of LLVM bitcode for COFF.
//!
//! A bitcode file participates in archive extraction and symbol resolution
//! just like an object file. Most have an IR symbol table, which we read in
//! parallel with native symbol tables without loading LLVM or decoding IR.
//! Once we know which files are live, we ask libLTO to optimize them together
//! and return COFF objects, then resolve the symbols again with those objects
//! in place of the bitcode. All the linking of machine code is done by mold.
//!
//! Use the libLTO that belongs to the compiler. Set MOLD_LTO_LIBRARY to its
//! path if the default (LTO.dll on Windows) is missing or too old.

mod plugin;
mod symtab;

use mold_common::endian::read_ul32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Defined,
    Weak,
    Common(u32),
    Undefined,
    WeakUndefined,
}

#[derive(Clone, Copy, Debug)]
pub struct Symbol {
    pub name: &'static [u8],
    pub kind: Kind,
}

#[derive(Debug)]
pub struct Module {
    pub symbols: Vec<Symbol>,
    pub directives: &'static [u8],
}

const BITCODE: &[u8] = b"BC\xc0\xde";
const WRAPPER: &[u8] = b"\xde\xc0\x17\x0b";

/// LLVM also accepts a wrapper with an offset and size of the bitstream.
fn bitcode(mut data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(WRAPPER) {
        let hdr = data.get(..20)?;
        let offset = read_ul32(&hdr[8..]) as usize;
        let size = read_ul32(&hdr[12..]) as usize;
        data = data.get(offset..)?.get(..size)?;
    }
    (data.starts_with(BITCODE) && data.len() > 4 && data.len().is_multiple_of(4)).then_some(data)
}

pub fn supports(triple: &[u8]) -> bool {
    triple.starts_with(b"x86_64-")
        && triple.split(|&b| b == b'-').any(|s| matches!(s, b"windows" | b"win32" | b"mingw32"))
}

pub fn check_target(triple: &[u8]) -> Result<(), String> {
    if supports(triple) {
        return Ok(());
    }
    let target = String::from_utf8_lossy(triple);
    Err(format!("expected x86-64 Windows bitcode, got '{target}'"))
}

/// Read external symbols and the equivalent of a native .drectve section.
pub fn parse(path: &str, data: &'static [u8]) -> Result<Module, String> {
    let (triple, module) = parse_lazy(path, data)?;
    check_target(triple)?;
    Ok(module)
}

/// Archive members may target another machine. Keep the triple with the
/// symbol table so we can check it only if the member is selected.
pub fn parse_lazy(path: &str, data: &'static [u8]) -> Result<(&'static [u8], Module), String> {
    let data = bitcode(data).ok_or_else(|| format!("{path}: invalid LLVM bitcode"))?;
    if let Some(info) = symtab::read(data) {
        return Ok(info);
    }
    // LLVM may omit the symbol table, and its on-disk format is versioned.
    // Let LLVM read the IR itself in these cases.
    plugin::read(path, data)
}

/// Full LTO merges all its inputs into a single object. ThinLTO produces
/// one object per module. `preserve` names the symbols that must still be
/// visible to the rest of the link.
pub fn compile(
    inputs: &[&crate::input_files::InputFile],
    preserve: &[&[u8]],
    args: &crate::cmdline::Args,
) -> Result<Vec<Vec<u8>>, String> {
    if inputs.is_empty() {
        return Err("LTO: no input modules".into());
    }
    plugin::compile(inputs, preserve, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitcode_wrapper() {
        let mut buf = Vec::from(WRAPPER);
        for n in [0u32, 20, 8, 0] {
            buf.extend(n.to_le_bytes());
        }
        buf.extend(BITCODE);
        buf.extend([0; 16]);
        assert_eq!(bitcode(&buf), Some(&buf[20..28]));
        assert!(bitcode(&buf[..27]).is_none());
        assert!(bitcode(&buf[..18]).is_none());
        buf[8..12].fill(0xff);
        assert!(bitcode(&buf).is_none());
        assert!(parse("bad.bc", BITCODE).is_err());
    }

    #[test]
    fn targets() {
        assert!(check_target(b"x86_64-pc-windows-msvc19.41.0").is_ok());
        assert!(check_target(b"aarch64-pc-windows-msvc").is_err());
        assert!(check_target(b"x86_64-unknown-linux-gnu").is_err());
    }
}
