//! Microsoft Program Database output. The linker passes the live object
//! files with their CodeView relocations applied. Only section numbers and
//! offsets relative to the output sections occur in the PDB.

use std::path::{Path, PathBuf};

use mold_common::endian::{read_ul16, read_ul32};
use rayon::prelude::*;

use crate::coff::{SectionHeader, records_from_bytes};

mod dbi;
mod gsi;
mod msf;
mod names;
mod symbols;
mod types;

/// Info, TPI, DBI and IPI have reserved stream indices 1 through 4. The
/// other stream numbers are chosen here and written into their users.
const TPI_HASH: u16 = 5;
const IPI_HASH: u16 = 6;
const GLOBALS: u16 = 7;
const PUBLICS: u16 = 8;
const SYMBOLS: u16 = 9;
const SECTIONS: u16 = 10;
const NAMES: u16 = 11;
const LINK_INFO: u16 = 12;
const MODULES: u16 = 13;

pub struct Pdb<'a> {
    /// Same byte order as the GUID in the PE CodeView (RSDS) record.
    pub guid: [u8; 16],
    pub machine: u16,
    pub page_size: Option<u32>,
    pub source_path: Option<&'a Path>,
    pub section_headers: &'a [u8],
    pub natvis: &'a [PathBuf],
    pub publics: Vec<Public<'a>>,
    pub modules: Vec<Module<'a>>,
}

pub struct Public<'a> {
    pub name: &'a [u8],
    pub section: u16,
    pub offset: u32,
    pub function: bool,
}

pub struct Module<'a> {
    pub name: &'a [u8],
    pub archive: Option<&'a [u8]>,
    /// Live .debug$S sections with relocations applied, in object order.
    pub symbols: Vec<Vec<u8>>,
    /// .debug$T (or .debug$P for a precompiled header).
    pub types: Option<&'a [u8]>,
    pub contributions: Vec<Contribution>,
}

#[derive(Clone, Copy)]
pub struct Contribution {
    /// One-based output section number.
    pub section: u16,
    pub offset: u32,
    pub size: u32,
    pub characteristics: u32,
}

trait WriteBytes {
    fn u16(&mut self, value: u16);
    fn u32(&mut self, value: u32);
    fn cstring(&mut self, bytes: &[u8]);
    fn align4(&mut self);
}

impl WriteBytes for Vec<u8> {
    fn u16(&mut self, value: u16) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn cstring(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
        self.push(0);
    }

    fn align4(&mut self) {
        self.resize(self.len().next_multiple_of(4), 0);
    }
}

// Name hash used in CodeView, GSI and the PDB string and type tables.
// An odd byte and the preceding 16-bit word each go in the low bits.
fn hash_string_v1(name: &[u8]) -> u32 {
    let (words, rest) = name.as_chunks::<4>();
    let mut h = words.iter().fold(0, |h, word| h ^ read_ul32(word));
    if rest.len() >= 2 {
        h ^= u32::from(read_ul16(rest));
    }
    if !rest.len().is_multiple_of(2) {
        h ^= u32::from(rest[rest.len() - 1]);
    }
    h |= 0x2020_2020;
    h ^= h >> 11;
    h ^ (h >> 16)
}

// CodeView uses CRC32 with zero initial state and no final inversion.
fn jam_crc(bytes: &[u8]) -> u32 {
    let mut crc = crc32fast::Hasher::new_with_initial(u32::MAX);
    crc.update(bytes);
    !crc.finalize()
}

// The compilation directory and /pdbsourcepath can both use the other
// platform's syntax. Keep absolute paths exactly as they were supplied.
fn absolute_path(name: &[u8], source_path: Option<&Path>) -> Vec<u8> {
    let Some(root) = source_path else { return name.to_vec() };
    if name.is_empty()
        || name.starts_with(b"/")
        || name.starts_with(b"\\\\")
        || matches!(name, [_, b':', b'/' | b'\\', ..])
    {
        return name.to_vec();
    }
    let root = root.as_os_str().as_encoded_bytes();
    let (prefix, sep, fixed) = if root.starts_with(b"/") {
        (&b"/"[..], b'/', 0)
    } else if root.starts_with(b"\\\\") {
        (&b"\\\\"[..], b'\\', 2)
    } else {
        (&b""[..], b'\\', usize::from(root.get(1) == Some(&b':')))
    };
    let mut parts = Vec::new();
    for path in [root, name] {
        for component in path.split(|&b| matches!(b, b'/' | b'\\')) {
            match component {
                b"." | b"" => (),
                b".." => {
                    if parts.len() > fixed {
                        parts.pop();
                    }
                }
                s => parts.push(s),
            }
        }
    }
    let mut out = Vec::with_capacity(root.len() + 1 + name.len());
    out.extend_from_slice(prefix);
    for (i, part) in parts.iter().enumerate() {
        if i != 0 {
            out.push(sep);
        }
        out.extend_from_slice(part);
    }
    out
}

fn streams(path: &Path, mut pdb: Pdb<'_>) -> Result<Vec<Vec<u8>>, String> {
    if !pdb.section_headers.len().is_multiple_of(size_of::<SectionHeader>()) {
        return Err("invalid section table in PDB".into());
    }
    let sections = records_from_bytes::<SectionHeader>(pdb.section_headers);
    if sections.len() >= u16::MAX as usize || pdb.modules.len() >= u16::MAX as usize {
        return Err("too many sections or modules in PDB".into());
    }

    // Public symbols are independent of all the CodeView data. Module
    // debug records, on the other hand, need the merged type indices.
    let (types, publics) =
        rayon::join(|| types::merge(&pdb.modules, path), || gsi::publics(pdb.publics));
    let types = types?;
    let (psi, mut records) = publics?;

    let cwd = std::env::current_dir().ok();
    let root = pdb.source_path.or(cwd.as_deref());
    let mut data = pdb
        .modules
        .par_iter_mut()
        .zip(types.maps)
        .enumerate()
        .map(|(i, (module, map))| {
            let result = symbols::merge(module, i as u16 + 1, &map, root);
            // Release relocated input buffers as each worker finishes.
            module.symbols.clear();
            result
        })
        .collect::<Result<Vec<_>, _>>()?;

    let pdb_path = absolute_path(path.as_os_str().as_encoded_bytes(), root);
    data.push(dbi::linker(&pdb_path, sections, root));
    let count = MODULES as usize + data.iter().filter(|d| dbi::has_stream(d)).count();
    if count > u16::MAX as usize {
        return Err("too many PDB module streams".into());
    }
    let mut streams = vec![Vec::new(); count];
    streams[2] = types.tpi;
    streams[4] = types.ipi;
    streams[TPI_HASH as usize] = types.tpi_hash;
    streams[IPI_HASH as usize] = types.ipi_hash;
    streams[PUBLICS as usize] = psi;
    streams[SECTIONS as usize] = pdb.section_headers.to_vec();

    // All output indices use input order, independent of worker count.
    let (dbi, gsi) = rayon::join(
        || dbi::build(&pdb_path, pdb.machine, root, sections, &pdb.modules, &data),
        || gsi::globals(&data, &mut records),
    );
    streams[3] = dbi?;
    streams[GLOBALS as usize] = gsi?;
    streams[SYMBOLS as usize] = records;
    names::add_streams(&mut streams, pdb.guid, &mut data, pdb.natvis)?;

    for (out, module) in
        streams[MODULES as usize..count].iter_mut().zip(data.into_iter().filter(dbi::has_stream))
    {
        *out = module.stream;
    }
    Ok(streams)
}

pub fn write(path: &Path, pdb: Pdb<'_>) -> Result<(), String> {
    let page_size = pdb.page_size;
    let streams = streams(path, pdb)?;
    msf::write(path, &streams, page_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_platform_source_paths() {
        let root = Some(Path::new(r"o:\fake\prefix"));
        assert_eq!(absolute_path(b"./test.cpp", root), br"o:\fake\prefix\test.cpp");
        assert_eq!(absolute_path(b"../test.cpp", root), br"o:\fake\test.cpp");
        assert_eq!(absolute_path(b"/src/test.cpp", root), b"/src/test.cpp");
        let root = Some(Path::new("/tmp"));
        assert_eq!(absolute_path(br"..\test.cpp", root), b"/test.cpp");
        assert_eq!(absolute_path(br"c:\src\test.cpp", root), br"c:\src\test.cpp");
    }

    #[test]
    fn dbi_orders_contributions_by_address() {
        use crate::coff::{FileRecord, IMAGE_FILE_MACHINE_AMD64, U32};

        let header = SectionHeader {
            name: *b".text\0\0\0",
            virtual_address: U32::new(0x1000),
            virtual_size: U32::new(48),
            characteristics: U32::new(0x60000020),
            ..Default::default()
        };
        let module = |name, offset, size| Module {
            name,
            archive: None,
            symbols: vec![],
            types: None,
            contributions: vec![Contribution {
                section: 1,
                offset,
                size,
                characteristics: 0x60000020,
            }],
        };
        let pdb = Pdb {
            guid: [42; 16],
            machine: IMAGE_FILE_MACHINE_AMD64,
            page_size: None,
            source_path: Some(Path::new(r"C:\src")),
            section_headers: header.as_bytes(),
            natvis: &[],
            publics: vec![],
            modules: vec![
                module(b"b.obj", 16, 32),
                module(b"empty.obj", 0, 0),
                module(b"a.obj", 0, 16),
            ],
        };
        let streams = streams(Path::new("test.pdb"), pdb).unwrap();
        // Only the synthetic linker module has its own symbol stream.
        assert_eq!(streams.len(), MODULES as usize + 1);
        assert_eq!(&streams[1][12..28], &[42; 16]);
        assert_eq!(streams[SECTIONS as usize], header.as_bytes());
        let dbi = &streams[3];
        let start = 64 + read_ul32(&dbi[24..]) as usize;
        assert_eq!(read_ul32(&dbi[28..]), 4 + 2 * 28);
        for (i, (offset, size, module)) in [(0, 16, 2), (16, 32, 0)].into_iter().enumerate() {
            let record = &dbi[start + 4 + i * 28..];
            assert_eq!(read_ul32(&record[4..]), offset);
            assert_eq!(read_ul32(&record[8..]), size);
            assert_eq!(read_ul16(&record[16..]), module);
        }
    }
}
