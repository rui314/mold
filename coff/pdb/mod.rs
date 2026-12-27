//! A Program Database (PDB) contains the debug information for an entire
//! PE image. One PDB holds the records from many object files. The PE's
//! debug directory tells the debugger where to find the PDB and gives its
//! GUID and age. We write a fresh database on every link, so the age is 1.
//!
//! A PDB is a set of numbered byte streams in a Multi-Stream File (MSF).
//! For example, a debugger can read the type of a local variable without
//! reading the types of every other variable, or find the source line for
//! an instruction without reading the line tables for unrelated files.
//!
//! The two most useful ways to navigate the streams are these.
//!
//! * Given an instruction address, use the PE section headers to find the
//!   section and offset within it. The debug information (DBI) stream lists
//!   which object file contributed each range of bytes to the image. The
//!   object's own stream holds the source lines and local symbols.
//! * Given a symbol name, look it up in the public or global symbol index.
//!   These point at a shared stream of CodeView records. A function record
//!   in that stream refers back to the procedure in its object's stream.
//!
//! The compiler uses type indices local to each object. Before copying a
//! symbol we have to translate its indices into the PDB's shared type (TPI)
//! and item ID (IPI) streams. This is why type merging precedes processing
//! the module streams. Public symbols use addresses assigned by PE layout.
//!
//! Each worker can process a module independently once its type map is
//! ready. We assign all externally visible numbers and offsets in input
//! order, regardless of which worker finishes first.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use mold_common::bytes::display;
use mold_common::endian::{read_ul16, read_ul32};
use mold_common::perf::Timer;
use rayon::prelude::*;

use crate::coff::{
    FileRecord, FpoData, FrameData, IMAGE_FILE_MACHINE_I386, Reloc, SectionHeader,
    records_from_bytes,
};
use crate::input_sections::SectionId;

pub use symbols::DebugSection;

type Relocate<'a> = dyn Fn(SectionId, &Reloc, &mut [u8]) + Sync + 'a;

mod dbi;
mod gsi;
mod msf;
mod names;
mod symbols;
mod type_records;
mod types;

// MSF stream zero is reserved. PDB assigns fixed numbers only to streams
// 1 through 4. The remaining streams are found by name or through fields
// in the fixed streams. Module streams start at MODULES and are followed
// by any embedded source files supplied with /natvis and x86 frame data.
const INFO: usize = 1;
const TPI: usize = 2;
const DBI: usize = 3;
const IPI: usize = 4;
const TPI_HASH: u16 = 5;
const IPI_HASH: u16 = 6;
const GLOBALS: u16 = 7;
const PUBLICS: u16 = 8;
const SYMBOLS: u16 = 9;
const SECTIONS: u16 = 10;
const NAMES: u16 = 11;
const LINK_INFO: u16 = 12;
const MODULES: u16 = 13;

pub struct Input<'a> {
    pub machine: u16,
    pub cpu: u16,
    pub page_size: Option<u32>,
    pub source_path: Option<&'a Path>,
    pub section_headers: &'a [u8],
    pub natvis: &'a [PathBuf],
    pub modules: Vec<Module<'a>>,
}

/// A linker-visible symbol. Its name is the spelling in the object file,
/// which may be decorated. Its address uses a one-based PE section number.
pub struct Public<'a> {
    pub name: &'a [u8],
    pub section: u16,
    pub offset: u32,
    pub function: bool,
}

pub struct Module<'a> {
    pub name: &'a [u8],
    pub archive: Option<&'a [u8]>,
    /// .debug$T (or .debug$P for a precompiled header).
    pub types: Option<&'a [u8]>,
    /// Clang's precomputed global type hashes (.debug$H).
    pub hashes: Option<&'a [u8]>,
    pub symbols: Vec<DebugSection<'a>>,
    pub old_fpo: Vec<FpoData>,
    pub first_contribution: Option<Contribution>,
}

/// A live input section's range in a PE section. The debugger uses these
/// ranges to decide which module has the line records for a given address.
#[derive(Clone, Copy)]
pub struct Contribution {
    /// Zero-based module number.
    pub module: u16,
    /// One-based output section number.
    pub section: u16,
    pub offset: u32,
    pub size: NonZeroU32,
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

// Replace each size with its starting offset and return the total size.
fn assign_offsets(sizes: &mut [u64]) -> u64 {
    let mut total = 0;
    for size in sizes {
        let len = *size;
        *size = total;
        total += len;
    }
    total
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

fn absolute_path(name: &[u8], source_path: Option<&Path>) -> Vec<u8> {
    let mut path = Vec::new();
    append_path(&mut path, name, source_path);
    path
}

// The compilation directory and /pdbsourcepath can both use the other
// platform's syntax. Keep absolute paths exactly as they were supplied.
pub(super) fn append_path(out: &mut Vec<u8>, name: &[u8], source_path: Option<&Path>) {
    let Some(root) = source_path else {
        out.extend_from_slice(name);
        return;
    };
    if name.is_empty()
        || name.starts_with(b"/")
        || name.starts_with(b"\\\\")
        || matches!(name, [_, b':', b'/' | b'\\', ..])
    {
        out.extend_from_slice(name);
        return;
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
    out.reserve(root.len() + 1 + name.len());
    out.extend_from_slice(prefix);
    for (i, part) in parts.iter().enumerate() {
        if i != 0 {
            out.push(sep);
        }
        out.extend_from_slice(part);
    }
}

/// Plan a complete PDB. Collect symbols and section contributions
/// after type merging has released its per-record digests and hash
/// table. The relocation callback applies one relocation to the field
/// at the start of a slice in the corresponding CodeView record.
pub fn build<'a>(
    path: &Path,
    mut pdb: Input<'a>,
    collect: impl FnOnce(&mut [Module<'a>]) -> (Vec<Public<'a>>, Vec<Contribution>),
    relocate: &'a Relocate<'a>,
    timer: &Timer,
) -> Result<Output<'a>, String> {
    if !pdb.section_headers.len().is_multiple_of(size_of::<SectionHeader>()) {
        return Err("invalid section table in PDB".into());
    }
    let sections = records_from_bytes::<SectionHeader>(pdb.section_headers);
    if sections.len() >= u16::MAX as usize || pdb.modules.len() >= u16::MAX as usize {
        return Err("too many sections or modules in PDB".into());
    }

    let (types, maps) = types::merge(&pdb.modules, path, &timer.child("pdb_types"))?;
    let t = timer.child("pdb_symbols");
    let (publics, contributions) = collect(&mut pdb.modules);
    drop(t);

    let t = timer.child("pdb_publics");
    let (psi, publics) = gsi::publics(publics)?;
    drop(t);

    let cwd = std::env::current_dir().ok();
    let root = pdb.source_path.or(cwd.as_deref());
    let t = timer.child("pdb_modules");
    let mut data = pdb
        .modules
        .par_iter()
        .zip(&maps)
        .enumerate()
        .map(|(i, (module, map))| {
            // S_PROCREF uses a one-based module number. Unlike a stream
            // number it counts every module, even one without debug data.
            symbols::plan(&module.symbols, i as u16 + 1, map, root, relocate)
                .map_err(|e| format!("{}: malformed .debug$S: {e}", display(module.name)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    drop(t);

    let pdb_path = absolute_path(path.as_os_str().as_encoded_bytes(), root);
    data.push(dbi::linker(pdb.cpu, &pdb_path, sections, root));
    let count = MODULES as usize + data.iter().filter(|d| dbi::has_stream(d)).count();
    if count > u16::MAX as usize {
        return Err("too many PDB module streams".into());
    }

    // All output indices use input order, independent of worker count.
    let t = timer.child("pdb_globals");
    let (gsi, records) = gsi::globals(&mut data, publics)?;
    drop(t);

    let t = timer.child("pdb_names");
    let mut names = names::Names::new();
    let (old_fpo, new_fpo) = collect_frames(&mut pdb, &mut data, &mut names);
    let (names, files) = names.build(count, &mut data, pdb.natvis)?;
    drop(t);

    let t = timer.child("pdb_dbi");
    let dbi = dbi::build(&pdb_path, &pdb, root, sections, &data, files, contributions)?;
    drop(t);

    let _t = timer.child("pdb_layout");
    let mut lengths = vec![0; count];
    names.add_sizes(&mut lengths);
    lengths[SECTIONS as usize] = pdb.section_headers.len();
    types.set_sizes(&mut lengths)?;
    lengths[DBI] = dbi.size();
    lengths[GLOBALS as usize] = gsi.size();
    lengths[PUBLICS as usize] = psi.size();
    lengths[SYMBOLS as usize] = records.size();
    for (len, module) in
        lengths[MODULES as usize..count].iter_mut().zip(data.iter().filter(|m| dbi::has_stream(m)))
    {
        *len = module.size();
    }
    let old_fpo = FrameStream::build(old_fpo, &mut lengths, |f| f.rva.get())?;
    let new_fpo = FrameStream::build(new_fpo, &mut lengths, |f| f.rva.get())?;
    let layout = msf::layout(&lengths, pdb.page_size)?;
    let inputs = pdb
        .modules
        .into_iter()
        .zip(maps)
        .map(|(m, types)| ModuleInput { name: m.name, sections: m.symbols, types })
        .collect();
    Ok(Output {
        layout,
        names,
        section_headers: pdb.section_headers,
        types,
        dbi,
        old_fpo,
        new_fpo,
        gsi,
        psi,
        records,
        modules: data,
        inputs,
        relocate,
    })
}

// Old FPO records come from .debug$F. New ones come from .debug$S
// and refer to unwind programs in the object's CodeView string table.
// Intern those strings in /names in the same order as the input files.
fn collect_frames<'a>(
    pdb: &mut Input,
    data: &mut [symbols::ModuleData<'a>],
    names: &mut names::Names<'a>,
) -> (Vec<FpoData>, Vec<FrameData>) {
    let mut old = Vec::new();
    let mut new = Vec::new();
    if pdb.machine == IMAGE_FILE_MACHINE_I386 {
        for (module, data) in pdb.modules.iter_mut().zip(data) {
            old.append(&mut module.old_fpo);
            for (mut frame, program) in std::mem::take(&mut data.frames) {
                frame.frame_func.set(names.insert(program));
                new.push(frame);
            }
        }
    }
    (old, new)
}

// x86 debuggers look up a stack frame by its PC in either of two
// optional, RVA-sorted streams. ICF may give several copies the same RVA.
struct FrameStream<T> {
    index: u16,
    records: Vec<T>,
}

impl<T: FileRecord> FrameStream<T> {
    fn build(
        mut records: Vec<T>,
        lengths: &mut Vec<usize>,
        rva: fn(&T) -> u32,
    ) -> Result<Self, String> {
        records.retain(|r| rva(r) != 0);
        records.par_sort_by_key(rva);
        records.dedup_by_key(|r| rva(r));
        let mut index = u16::MAX;
        if !records.is_empty() {
            if lengths.len() >= u16::MAX as usize {
                return Err("too many PDB streams".into());
            }
            index = lengths.len() as u16;
            lengths.push(records.len() * size_of::<T>());
        }
        Ok(Self { index, records })
    }

    fn write(self, buffers: &mut [&mut [u8]]) -> u16 {
        if self.index != u16::MAX {
            T::write_all(&self.records, buffers[self.index as usize]);
        }
        self.index
    }
}

// The DBI has consumed each module's section contributions. Only its
// CodeView records and local-to-global type map are still needed.
struct ModuleInput<'a> {
    name: &'a [u8],
    sections: Vec<DebugSection<'a>>,
    types: types::TypeMap,
}

/// The layout assigns a contiguous destination to every stream. Retain
/// the input records and the offsets assigned to them until the output
/// is mapped. Stream writers do not need to know the MSF page numbers.
pub struct Output<'a> {
    layout: msf::Layout,
    names: names::NamedStreams,
    section_headers: &'a [u8],
    types: types::Types<'a>,
    dbi: dbi::Dbi,
    old_fpo: FrameStream<FpoData>,
    new_fpo: FrameStream<FrameData>,
    gsi: gsi::Gsi,
    psi: gsi::Psi,
    records: gsi::Records<'a>,
    modules: Vec<symbols::ModuleData<'a>>,
    inputs: Vec<ModuleInput<'a>>,
    relocate: &'a Relocate<'a>,
}

impl Output<'_> {
    pub fn file_size(&self) -> u64 {
        self.layout.file_size()
    }

    pub fn write(
        self,
        out: &mut [u8],
        image: &[u8],
        guid: Option<[u8; 16]>,
        timer: &Timer,
    ) -> Result<[u8; 16], String> {
        let Self {
            layout,
            names,
            section_headers,
            types,
            dbi,
            old_fpo,
            new_fpo,
            gsi,
            psi,
            records,
            modules,
            inputs,
            relocate,
        } = self;
        let mut buffers = layout.streams(out);

        let t = timer.child("write_type_streams");
        types.write(&mut buffers)?;
        drop(t);

        let t = timer.child("write_indices");
        let old = old_fpo.write(&mut buffers);
        let new = new_fpo.write(&mut buffers);
        dbi.write(buffers[DBI], old, new);
        gsi.write(buffers[GLOBALS as usize]);
        psi.write(buffers[PUBLICS as usize]);
        drop(t);

        let t = timer.child("write_symbols");
        records.write(&modules, buffers[SYMBOLS as usize]);
        drop(t);

        let t = timer.child("write_modules");
        // An object with no debug records has a module number but no
        // stream. Preserve the original number to look up its type map.
        let jobs: Vec<_> = modules
            .into_iter()
            .enumerate()
            .filter(|(_, module)| dbi::has_stream(module))
            .zip(&mut buffers[MODULES as usize..])
            .collect();
        jobs.into_par_iter().try_for_each(|((i, module), dst)| {
            if i == inputs.len() {
                dst.copy_from_slice(&module.linker);
                return Ok(());
            }
            let input = &inputs[i];
            module
                .write(&input.sections, &input.types, dst, relocate)
                .map_err(|e| format!("{}: malformed .debug$S: {e}", display(input.name)))
        })?;
        inputs.into_par_iter().with_min_len(128).for_each(drop);
        drop(t);

        let t = timer.child("write_names");
        buffers[SECTIONS as usize].copy_from_slice(section_headers);
        names.write(&mut buffers);
        drop(t);

        let t = timer.child("pdb_guid");
        let guid = guid.unwrap_or_else(|| compute_guid(image, &buffers, layout.page_size));
        names::set_guid(buffers[INFO], &guid);
        drop(t);
        let _t = timer.child("finish_msf");
        layout.finish(out);
        Ok(guid)
    }
}

/// A debugger uses the GUID and age to decide whether it can reuse a
/// cached PDB. The image alone does not identify a PDB. Changing just
/// the line numbers, the compiler PDB or a NatVis file can leave the
/// code and data unchanged. Use the finished streams so we include
/// exactly the debug data we will write, even for external inputs.
pub(crate) fn compute_guid(image: &[u8], streams: &[&mut [u8]], page_size: usize) -> [u8; 16] {
    // The page size, stream lengths and contents determine the entire
    // MSF file, including the directory and padding. Hash fixed-size
    // chunks in parallel like the ELF build ID, combining them in file
    // order so the result is independent of the number of threads.
    let mut hash = blake3::Hasher::new();
    hash.update(&(page_size as u32).to_le_bytes());
    hash.update(&(streams.len() as u32).to_le_bytes());
    let mut chunks = Vec::new();
    for data in std::iter::once(image).chain(streams.iter().map(|v| &**v)) {
        hash.update(&(data.len() as u64).to_le_bytes());
        chunks.extend(data.chunks(4 << 20));
    }
    // The large streams come first, followed by thousands of small
    // modules. Let other workers steal individual 4 MiB chunks, or
    // one task can end up hashing most of the bytes.
    let hashes: Vec<_> =
        chunks.into_par_iter().with_max_len(1).map(|data| *blake3::hash(data).as_bytes()).collect();
    hash.update(hashes.as_flattened());
    hash.finalize().as_bytes()[..16].try_into().unwrap()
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
    fn dbi_preserves_contribution_order() {
        use crate::coff::{FileRecord, IMAGE_FILE_MACHINE_AMD64, U32};

        let header = SectionHeader {
            name: *b".text\0\0\0",
            virtual_address: U32::new(0x1000),
            virtual_size: U32::new(48),
            characteristics: U32::new(0x60000020),
            ..Default::default()
        };
        let module = |name| Module {
            name,
            archive: None,
            types: None,
            hashes: None,
            symbols: vec![],
            old_fpo: vec![],
            first_contribution: None,
        };
        let pdb = Input {
            machine: IMAGE_FILE_MACHINE_AMD64,
            cpu: 0xd0,
            page_size: None,
            source_path: Some(Path::new(r"C:\src")),
            section_headers: header.as_bytes(),
            natvis: &[],
            modules: vec![module(b"b.obj"), module(b"empty.obj"), module(b"a.obj")],
        };
        let collect = |modules: &mut [Module<'_>]| {
            let records = [(2, 0, 16), (0, 16, 32)].map(|(module, offset, size)| {
                let c = Contribution {
                    module,
                    section: 1,
                    offset,
                    size: NonZeroU32::new(size).unwrap(),
                    characteristics: 0x60000020,
                };
                modules[module as usize].first_contribution = Some(c);
                c
            });
            (vec![], records.into())
        };
        let timer = mold_common::perf::Timers::disabled().start("prepare_pdb");
        let output =
            build(Path::new("test.pdb"), pdb, collect, &|_, _, _| unreachable!(), &timer).unwrap();
        let mut bytes = vec![0; output.file_size() as usize];
        let guid = output.write(&mut bytes, b"image", None, &timer).unwrap();
        let stream = |n| msf::read_stream(&bytes, n).unwrap();
        // Only the synthetic linker module has its own symbol stream.
        assert!(!stream(MODULES.into()).is_empty());
        assert!(msf::read_stream(&bytes, u32::from(MODULES) + 1).is_err());
        let info = stream(INFO as u32);
        assert_eq!(&info[4..8], &guid[..4]);
        assert_eq!(&info[12..28], &guid);
        assert_eq!(stream(SECTIONS.into()), header.as_bytes());
        let dbi = stream(DBI as u32);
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
