//! Merge the CodeView types from all input files. CodeView uses local
//! indices for references between records. The same pointer type in two
//! files need not have the same bytes, as the pointee's index may differ.
//!
//! An object's .debug$T may contain types directly, refer to the types
//! in a precompiled header (.debug$P), or name a compiler PDB (/Zi).
//! A compiler PDB may be shared by many objects. Open a candidate once
//! and give all objects that chose it the same type index map.
//!
//! Each file is a DAG, even when the source language has recursive types.
//! A forward declaration is its own CodeView record. Read Clang's global
//! type hashes from .debug$H and compute missing hashes in dependency
//! order. Like lld we assume that equal 64-bit hashes identify equal
//! records. Group the records in parallel as in ICF and pick the
//! earliest occurrence in input order, with PCH producers before their
//! users and dependencies before their users within each file. A type
//! picked this way can only refer to a type that was picked earlier.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use bstr::ByteSlice;
use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};
use mold_common::hyperloglog::HyperLogLog;
use mold_common::icf::{self, Digest};
use mold_common::output_file::split_at_offsets;
use mold_common::parallel::extend_batches;
use mold_common::perf::Timer;
use mold_common::siphash::SipHash13_64;
use mold_common::warn;
use rayon::prelude::*;

use super::msf::read_stream;
use super::type_records::{
    self, FIRST, LF_ENDPRECOMP, LF_FUNC_ID, LF_MFUNC_ID, LF_PRECOMP, LF_TYPESERVER2, Remap, Space,
};
use super::{IPI, IPI_HASH, Module, TPI, TPI_HASH, WriteBytes, assign_offsets};
use crate::coff::{FileRecord, U64, records_from_bytes};
use crate::input_files::{MIN_READ, read_for_scan};
use crate::repro;

const NOT_TRANSLATED: u32 = 7;

// Hash and emit the same aligned bytes even if a .debug$T stream
// omitted the LF_PAD3, LF_PAD2, LF_PAD1 sequence.
fn copy_record(dst: &mut [u8], src: &[u8]) {
    dst[..src.len()].copy_from_slice(src);
    if src.len() != dst.len() {
        for (i, byte) in dst[src.len()..].iter_mut().rev().enumerate() {
            *byte = 0xf1 + i as u8;
        }
        write_ul16(dst, (dst.len() - 2) as u16);
    }
}

pub(super) struct Types<'a> {
    table: Table<'a>,
    tpi: Stream,
    ipi: Stream,
}

impl Types<'_> {
    pub fn set_sizes(&self, lengths: &mut [usize]) -> Result<(), String> {
        (lengths[TPI], lengths[TPI_HASH as usize]) = self.tpi.sizes()?;
        (lengths[IPI], lengths[IPI_HASH as usize]) = self.ipi.sizes()?;
        Ok(())
    }

    pub fn write(self, streams: &mut [&mut [u8]]) -> Result<(), String> {
        let [tpi, ipi, tpi_hash, ipi_hash] =
            streams.get_disjoint_mut([TPI, IPI, TPI_HASH as usize, IPI_HASH as usize]).unwrap();
        self.tpi.write(&self.table, TPI_HASH, tpi, tpi_hash)?;
        self.ipi.write(&self.table, IPI_HASH, ipi, ipi_hash)
    }
}

/// In an object file one sequence numbers both types and IDs. A PDB
/// type server has two sequences, both starting at 0x1000. Keep their
/// mappings in one vector with a boundary at the first ID.
#[derive(Default)]
struct Indices {
    // A slot holds zero until all references in the record are resolved,
    // then a temporary ID and finally the output TPI or IPI index.
    slots: Vec<u32>,
    first_id: Option<usize>,
    // In a /Yu object the first prefix_len indices belong to the PCH.
    // Share them with its producer instead of copying them per object.
    prefix_len: usize,
}

impl Indices {
    fn lookup(&self, prefix: &[u32], index: u32, space: Space) -> Option<u32> {
        if index < FIRST {
            return Some(index);
        }
        // A decorated item ID has its high bit set.
        let i = (index & 0x7fff_ffff).checked_sub(FIRST)? as usize;
        if i < self.prefix_len {
            return prefix.get(i).copied();
        }
        let mut slot = i - self.prefix_len;
        if let Some(first) = self.first_id {
            match space {
                Space::Type if slot >= first => return None,
                Space::Type => {}
                Space::Id => slot = first.checked_add(slot)?,
            }
        }
        self.slots.get(slot).copied().filter(|&v| v != 0)
    }
}

/// Modules using the same compiler PDB or precompiled header share its
/// map. The last map allows conversion of S_GPROC32_ID to S_GPROC32.
#[derive(Clone, Default)]
pub(super) struct TypeMap {
    indices: Arc<Indices>,
    prefix: Option<Arc<Indices>>,
    functions: Arc<Vec<u32>>,
}

impl TypeMap {
    fn lookup(&self, index: u32, space: Space) -> u32 {
        let prefix = self.prefix.as_ref().map_or(&[][..], |p| p.slots.as_slice());
        self.indices.lookup(prefix, index, space).unwrap_or(NOT_TRANSLATED)
    }

    pub(super) fn ty(&self, index: u32) -> u32 {
        self.lookup(index, Space::Type)
    }

    pub(super) fn id(&self, index: u32) -> u32 {
        self.lookup(index, Space::Id)
    }

    pub(super) fn function_type(&self, index: u32) -> u32 {
        match self.id(index).checked_sub(FIRST) {
            Some(i) => self.functions.get(i as usize).copied().unwrap_or(NOT_TRANSLATED),
            None if index < FIRST => index,
            None => NOT_TRANSLATED,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Record {
    file: u16,
    // The padded length is at most 64 KiB, so a count of four-byte
    // words leaves room for the type server's stream selector.
    words_and_ipi: u16,
    offset: u32,
}

impl Record {
    fn is_from_ipi(self) -> bool {
        self.words_and_ipi & 0x8000 != 0
    }

    fn size(self) -> u32 {
        u32::from(self.words_and_ipi & 0x7fff) * 4
    }
}

// Each file has a local type graph. A PCH's records are in a separate
// graph shared by all its users. Keep the original bytes for the output
// pass so we do not copy every occurrence of every type.
#[derive(Default)]
struct Source<'a> {
    indices: Indices,
    prefix: Option<usize>,
    end_pch: Option<(u32, usize)>,
    digests: Cow<'a, [U64]>,
    start: u32,
    input: Input<'a>,
}

#[derive(Default)]
struct Input<'a> {
    data: Cow<'a, [u8]>,
    ids: Vec<u8>,
}

impl Input<'_> {
    fn data(&self, record: Record) -> &[u8] {
        let bytes = if record.is_from_ipi() { &self.ids[..] } else { &self.data[..] };
        let bytes = &bytes[record.offset as usize..];
        &bytes[..read_ul16(bytes) as usize + 2]
    }
}

fn next_record<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], String> {
    if bytes.len() < 4 {
        return Err("truncated CodeView type record".into());
    }
    let len = read_ul16(bytes) as usize + 2;
    if len < 4 || len > bytes.len() || len.next_multiple_of(4) - 2 > u16::MAX as usize {
        return Err("invalid CodeView type record size".into());
    }
    let (record, rest) = bytes.split_at(len);
    *bytes = rest;
    Ok(record)
}

// Clang emits one 8-byte BLAKE3 hash per record. Version 1 appends a
// bit per record to distinguish IDs from types. We get that information
// from the type records when collecting the winners.
fn hash_data(data: &[u8]) -> Option<&[u8]> {
    let hashes = data.get(8..)?;
    if read_ul32(data) != 0x0133_c9c5 || read_ul16(&data[6..]) != 2 {
        return None;
    }
    let len = match read_ul16(&data[4..]) {
        0 if hashes.len().is_multiple_of(8) => hashes.len(),
        1 => {
            let n = (hashes.len() as u64 * 8 / 65) as usize;
            if hashes.len() != n * 8 + n.div_ceil(8) {
                return None;
            }
            n * 8
        }
        _ => return None,
    };
    Some(&hashes[..len])
}

fn debug_hashes(data: &[u8]) -> Option<Cow<'_, [U64]>> {
    // Hashes are much smaller than the corresponding type records.
    Some(match read_for_scan(hash_data(data)?, 32 * 1024) {
        Cow::Borrowed(bytes) => Cow::Borrowed(records_from_bytes(bytes)),
        Cow::Owned(bytes) => Cow::Owned(records_from_bytes(&bytes).to_vec()),
    })
}

enum TypeHasher {
    Blake3,
    SipHash([u8; 16]),
}

impl TypeHasher {
    fn hash(&self, bytes: &[u8]) -> U64 {
        match self {
            Self::Blake3 => U64::parse(blake3::hash(bytes).as_bytes()),
            Self::SipHash(key) => {
                let mut hash = SipHash13_64::new(key);
                hash.update(bytes);
                let mut buf = [0; 8];
                hash.finish(&mut buf);
                U64::parse(&buf)
            }
        }
    }
}

impl Source<'_> {
    // When .debug$H is present this is the only sequential scan of
    // .debug$T. Check the record boundaries here and keep offsets just
    // for the winners.
    fn for_each_record(
        &self,
        file: usize,
        count: usize,
        mut visit: impl FnMut(usize, Record),
    ) -> Result<(), String> {
        let first_id = self.indices.first_id;
        let types = read_for_scan(&self.input.data, MIN_READ);
        let mut pos = 0;
        let mut next = |i| -> Result<Record, String> {
            let from_ipi = first_id.is_some_and(|n| i >= n);
            let data = if from_ipi { &self.input.ids[..] } else { &types[..] };
            // Type servers supply two streams, each with its own header.
            if first_id.is_some() && (i == 0 || first_id == Some(i)) {
                pos = read_ul32(&data[4..]) as usize;
            }
            let offset = pos as u32;
            let rec = next_record(&mut &data[pos..])?;
            pos += rec.len();
            let words_and_ipi = rec.len().div_ceil(4) as u16 | (u16::from(from_ipi) << 15);
            Ok(Record { file: file as u16, words_and_ipi, offset })
        };

        if self.indices.slots.is_empty() {
            for i in 0..count {
                visit(i, next(i)?);
            }
        } else {
            // A forward reference or LF_ENDPRECOMP requires the original
            // index map. Restore dependency order one file at a time.
            let mut records = vec![Record::default(); count];
            for (i, &id) in self.indices.slots.iter().enumerate() {
                let record = next(i)?;
                if id >= FIRST {
                    records[(id - FIRST) as usize] = record;
                }
            }
            for (i, record) in records.into_iter().enumerate() {
                visit(i, record);
            }
        }
        if first_id.is_none() && pos != types.len() {
            return Err(".debug$H and .debug$T record counts differ".into());
        }
        Ok(())
    }

    fn read(
        &mut self,
        bytes: &[u8],
        pch: Option<&Source<'_>>,
        hasher: &TypeHasher,
    ) -> Result<(), String> {
        let data = read_for_scan(bytes, MIN_READ);
        let mut bytes = &data[..];
        let prefix = pch.map_or(&[][..], |s| &s.indices.slots[..self.indices.prefix_len]);

        let mut rest = bytes;
        let mut count = 0;
        while !rest.is_empty() {
            next_record(&mut rest)?;
            count += 1;
        }

        // Both arrays stay live until we group the types from every
        // object. Avoid leaving unused capacity in every file.
        self.indices.slots.reserve_exact(count);
        let digests = self.digests.to_mut();
        digests.reserve_exact(count);

        let mut aligned = Vec::new();
        let mut scratch = Vec::new();
        // Usually a record only refers backwards, so both collections
        // stay empty. For a forward reference, defer the original bytes
        // under one unresolved index. Retry the record once that index
        // is known. A second unresolved reference can defer it again.
        let mut waiting = HashMap::<u32, Vec<_>>::new();
        let mut ready = Vec::new();
        // A type server restarts the numbering for IPI. A /Yu object
        // starts after the indices supplied by its precompiled header.
        let base = self.indices.first_id.unwrap_or(0);
        while !bytes.is_empty() {
            let rec = next_record(&mut bytes)?;
            let slot = self.indices.slots.len();
            if read_ul16(&rec[2..]) == LF_ENDPRECOMP {
                let sig = read_ul32(rec.get(4..8).ok_or("truncated LF_ENDPRECOMP")?);
                self.end_pch = Some((sig, slot));
                // The marker consumes a slot in the producer, but is
                // not itself emitted to the PDB.
                self.indices.slots.push(NOT_TRANSLATED);
                continue;
            }
            self.indices.slots.push(0);

            let mut next = Some((slot, rec));
            while let Some((slot, rec)) = next {
                // Match LLVM's GloballyHashedType. Hash the whole record
                // with each non-primitive index replaced in place by the
                // referenced record's 8-byte hash.
                let data = if rec.len().is_multiple_of(4) {
                    rec
                } else {
                    aligned.resize(rec.len().next_multiple_of(4), 0);
                    copy_record(&mut aligned, rec);
                    &aligned
                };
                let mut missing = None;
                let mut pos = 0;
                scratch.clear();
                let ok = type_records::visit(data, |offset, index, space| {
                    let Some(child) = self.indices.lookup(prefix, index, space) else {
                        missing = Some(index & 0x7fff_ffff);
                        return;
                    };
                    scratch.extend_from_slice(&data[pos..offset]);
                    if child < FIRST {
                        scratch.extend_from_slice(&child.to_le_bytes());
                    } else {
                        let i = ((index & 0x7fff_ffff) - FIRST) as usize;
                        let hashes =
                            if i < prefix.len() { &pch.unwrap().digests[..] } else { &digests[..] };
                        scratch.extend_from_slice(hashes[(child - FIRST) as usize].as_bytes());
                    }
                    pos = offset + 4;
                });
                if ok.is_none() {
                    return Err(format!("malformed CodeView type {:#x}", read_ul16(&rec[2..])));
                }
                if let Some(index) = missing {
                    waiting.entry(index).or_default().push((slot, rec));
                } else {
                    let bytes = if pos == 0 {
                        data
                    } else {
                        scratch.extend_from_slice(&data[pos..]);
                        &scratch
                    };
                    self.indices.slots[slot] = FIRST + digests.len() as u32;
                    digests.push(hasher.hash(bytes));
                    if !waiting.is_empty() {
                        let index = FIRST + (slot - base + prefix.len()) as u32;
                        if let Some(dependents) = waiting.remove(&index) {
                            ready.extend(dependents);
                        }
                    }
                }
                next = ready.pop();
            }
        }
        if let Some(index) = waiting.keys().min() {
            return Err(format!("invalid or cyclic CodeView type reference {index:#x}"));
        }
        Ok(())
    }

    fn read_stream(&mut self, data: &[u8], hasher: &TypeHasher) -> Result<(), String> {
        if data.len() < 20 || read_ul32(&data[8..]) != FIRST {
            return Err("invalid type stream header".into());
        }
        let header = read_ul32(&data[4..]) as usize;
        let end = read_ul32(&data[12..]);
        let bytes = read_ul32(&data[16..]) as usize;
        let records =
            data.get(header..).and_then(|s| s.get(..bytes)).ok_or("truncated type stream")?;
        let first = self.indices.slots.len();
        self.read(records, None, hasher)?;
        if end.checked_sub(FIRST) != Some((self.indices.slots.len() - first) as u32) {
            return Err("type stream record count mismatch".into());
        }
        Ok(())
    }
}

type Guid = [u8; 16];
type ServerId = (Guid, usize);

// The Visual C++ runtime ships several different PDBs with the same
// all-ones GUID. Check each candidate's GUID and age, and share a type
// index map only between objects that resolve to the same file.
struct Candidate {
    id: ServerId,
    path: PathBuf,
    data: OnceLock<Result<Option<Header>, String>>,
}

struct Header {
    signature: Result<(Guid, u32), String>,
    data: &'static [u8],
}

impl Candidate {
    fn open(&self) -> Result<Option<Header>, String> {
        let path = repro::type_server_path(self.id);
        let path = path.as_deref().unwrap_or(&self.path);
        let data = match crate::input_files::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let signature = read_stream(data, 1).and_then(|info| {
            let guid = info.get(12..28).ok_or("truncated PDB info stream")?.try_into().unwrap();
            Ok((guid, read_ul32(&info[8..])))
        });
        Ok(Some(Header { signature, data }))
    }
}

type Candidates = HashMap<(usize, PathBuf), Arc<Candidate>>;

struct Server<'a> {
    guid: Guid,
    name: &'a [u8],
    age: u32,
    paths: Vec<Arc<Candidate>>,
}

impl<'a> Server<'a> {
    fn parse(record: &'a [u8]) -> Result<Self, String> {
        if record.len() < 25 {
            return Err("truncated LF_TYPESERVER2".into());
        }
        let guid = record[4..20].try_into().unwrap();
        let age = read_ul32(&record[20..]);
        let name = &record[24..];
        let name = &name[..memchr::memchr(0, name).ok_or("unterminated type server path")?];
        Ok(Self { guid, name, age, paths: Vec::new() })
    }

    fn search(
        &mut self,
        object: &Path,
        output: &Path,
        files: &mut Candidates,
    ) -> Result<(), String> {
        let filename = self.name.rsplit(|&c| c == b'/' || c == b'\\').next().unwrap();
        let filename = filename.to_os_str().map_err(|_| "invalid type server file name")?;
        let path = self.name.to_os_str().map_err(|_| "invalid type server path")?;
        let paths =
            [PathBuf::from(path), object.with_file_name(filename), output.with_file_name(filename)];
        // The three roots can coincide in the original build but refer
        // to different directories after extracting a reproducer.
        for (i, path) in paths.into_iter().enumerate() {
            let id = (self.guid, files.len());
            let file = files
                .entry((i, path.clone()))
                .or_insert_with(|| Arc::new(Candidate { id, path, data: OnceLock::new() }));
            self.paths.push(file.clone());
        }
        Ok(())
    }

    // A moved object or archive can have a valid PDB next to it while
    // a new build is still writing the file at the original path.
    fn find(&self) -> Result<(ServerId, &'static [u8]), String> {
        let mut error = None;
        let mut last = None;
        for file in &self.paths {
            let path = file.path.display();
            let header = match file.data.get_or_init(|| file.open()) {
                Ok(Some(h)) => h,
                Ok(None) => continue,
                Err(e) => {
                    error = Some(format!("{path}: {e}"));
                    continue;
                }
            };
            last = Some((file.id, header.data));
            match &header.signature {
                Ok((guid, age)) if *guid == self.guid && *age >= self.age => {
                    repro::record_type_server(file.id, header.data);
                    return Ok((file.id, header.data));
                }
                Ok(_) => error = Some(format!("{path} does not match the object file")),
                Err(e) => error = Some(format!("{path}: {e}")),
            }
        }
        // Preserve a mismatched or malformed PDB for a failing link.
        if let Some((id, data)) = last {
            repro::record_type_server(id, data);
        }
        Err(error.unwrap_or_else(|| format!("{} not found", display(self.name))))
    }

    fn load(data: &[u8], hasher: &TypeHasher) -> Result<Source<'static>, String> {
        let mut source = Source::default();
        let tpi = read_stream(data, 2)?;
        source.read_stream(&tpi, hasher)?;
        source.input.data = Cow::Owned(tpi);
        source.indices.first_id = Some(source.indices.slots.len());
        // Some older compiler PDBs have only a type stream.
        if let Ok(ipi) = read_stream(data, 4)
            && !ipi.is_empty()
        {
            source.read_stream(&ipi, hasher)?;
            source.input.ids = ipi;
        }
        Ok(source)
    }
}

enum Job<'a> {
    Object(&'a [u8]),
    Server(usize),
}

struct Precomp<'a> {
    module: usize,
    signature: u32,
    count: usize,
    records: &'a [u8],
}

/// Return one source per type stream and a source index per module.
/// PCH consumers are placed after their producers regardless of the
/// command-line order. This also allows them to share the PCH map.
fn load_sources<'a>(
    modules: &[Module<'a>],
    output: &Path,
) -> Result<(Vec<Source<'a>>, Vec<usize>), String> {
    let mut jobs = Vec::<(usize, Job<'_>)>::new();
    let mut module_sources = vec![0; modules.len()];
    let mut requests = HashMap::<_, usize>::new();
    let mut servers = Vec::<(usize, Server<'_>)>::new();
    let mut candidates = HashMap::<Guid, Candidates>::new();
    let mut users = Vec::new();

    // Reading the first record can fault in a page for each object.
    // Read the headers in parallel, then assign source IDs in input order.
    let headers: Vec<_> = modules
        .par_iter()
        .map(|module| {
            let data = module.types.unwrap_or_default();
            if data.is_empty() {
                return Some((0, data));
            }
            let data = data.strip_prefix(&4u32.to_le_bytes())?;
            Some((data.get(2..4).map_or(0, read_ul16), data))
        })
        .collect();
    for (i, header) in headers.into_iter().enumerate() {
        let module = &modules[i];
        let (first, mut data) = header
            .ok_or_else(|| format!("{}: unknown CodeView type signature", display(module.name)))?;
        match first {
            LF_TYPESERVER2 => {
                let mut server = Server::parse(next_record(&mut data)?)?;
                let name = module.archive.unwrap_or(module.name);
                let object = Path::new(name.to_os_str().map_err(|_| "invalid object path")?);
                // Objects in different directories may have been shipped
                // with different copies of the same named compiler PDB.
                let key = (server.guid, server.name, object.parent());
                let id = if let Some(&id) = requests.get(&key) {
                    let prev = &mut servers[id].1;
                    prev.age = prev.age.max(server.age);
                    id
                } else {
                    server.search(object, output, candidates.entry(server.guid).or_default())?;
                    let id = servers.len();
                    servers.push((i, server));
                    requests.insert(key, id);
                    id
                };
                jobs.push((i, Job::Server(id)));
            }
            LF_PRECOMP => {
                let rec = next_record(&mut data)?;
                if rec.len() < 16 || read_ul32(&rec[4..]) != FIRST {
                    return Err(format!("{}: invalid LF_PRECOMP", display(module.name)));
                }
                users.push(Precomp {
                    module: i,
                    count: read_ul32(&rec[8..]) as usize,
                    signature: read_ul32(&rec[12..]),
                    records: data,
                });
            }
            _ => {
                module_sources[i] = jobs.len();
                jobs.push((i, Job::Object(data)));
            }
        }
    }

    // Different requests can resolve to a single PDB. Keep the first
    // job for each actual file and redirect later modules to its map.
    let resolved: Vec<_> = servers
        .par_iter()
        .map(|(i, server)| match server.find() {
            Ok(file) => Some(file),
            Err(e) => {
                let name = display(modules[*i].name);
                warn!("{name}: unable to load type server PDB: {e}");
                None
            }
        })
        .collect();
    if !servers.is_empty() {
        let mut seen = HashMap::new();
        let mut next = 0;
        jobs.retain(|&(i, ref job)| {
            if let Job::Server(id) = job
                && let Some((file, _)) = resolved[*id]
            {
                let first = *seen.entry(file).or_insert(next);
                if first != next {
                    module_sources[i] = first;
                    return false;
                }
            }
            module_sources[i] = next;
            next += 1;
            true
        });
    }

    // All sources must agree on the hash of a type. If no object
    // supplies hashes, use SipHash for these short records.
    let has_ghash = jobs.iter().any(|(i, job)| {
        matches!(job, Job::Object(_))
            && modules[*i].hashes.and_then(hash_data).is_some_and(|h| !h.is_empty())
    });
    let hasher = if has_ghash { TypeHasher::Blake3 } else { TypeHasher::SipHash(icf::new_key()) };

    let mut sources = jobs
        .into_par_iter()
        .map(|(i, job)| -> Result<Source<'a>, String> {
            let name = display(modules[i].name);
            match job {
                Job::Object(records) => {
                    let mut source = Source::default();
                    if let Some(hashes) = modules[i].hashes.and_then(debug_hashes) {
                        if hashes.len() > records.len() / 4 {
                            return Err(format!("{name}: too many hashes in .debug$H"));
                        }
                        source.digests = hashes;
                    } else {
                        source.read(records, None, &hasher).map_err(|e| format!("{name}: {e}"))?;
                    }
                    source.input.data = Cow::Borrowed(records);
                    Ok(source)
                }
                Job::Server(id) => match resolved[id] {
                    None => Ok(Source::default()),
                    Some((_, data)) => Ok(Server::load(data, &hasher).unwrap_or_else(|e| {
                        warn!("{name}: unable to load type server PDB: {e}");
                        Source::default()
                    })),
                },
            }
        })
        .collect::<Result<Vec<_>, _>>()?;

    if !users.is_empty() {
        let mut headers = HashMap::new();
        for (i, source) in sources.iter().enumerate() {
            if let Some(key) = source.end_pch {
                headers.entry(key).or_insert(i);
            }
        }
        for (j, user) in users.iter().enumerate() {
            module_sources[user.module] = sources.len() + j;
        }
        let extra = users
            .into_par_iter()
            .map(|user| -> Result<Source<'a>, String> {
                let name = display(modules[user.module].name);
                let Some(&i) = headers.get(&(user.signature, user.count)) else {
                    warn!(
                        "{name}: missing precompiled header with signature {:#x}",
                        user.signature
                    );
                    return Ok(Source::default());
                };
                let mut source = Source { prefix: Some(i), ..Default::default() };
                source.indices.prefix_len = user.count;
                source
                    .read(user.records, Some(&sources[i]), &hasher)
                    .map_err(|e| format!("{name}: {e}"))?;
                source.input.data = Cow::Borrowed(user.records);
                Ok(source)
            })
            .collect::<Result<Vec<_>, _>>()?;
        sources.extend(extra);
    }
    Ok((sources, module_sources))
}

struct Table<'a> {
    inputs: Vec<Input<'a>>,
    maps: Vec<TypeMap>,
}

impl Table<'_> {
    fn data(&self, r: Record) -> &[u8] {
        self.inputs[r.file as usize].data(r)
    }

    fn function_type(&self, r: Record) -> u32 {
        let record = self.data(r);
        if !matches!(read_ul16(&record[2..]), LF_FUNC_ID | LF_MFUNC_ID) {
            return NOT_TRANSLATED;
        }
        record.get(8..12).map_or(NOT_TRANSLATED, |n| self.maps[r.file as usize].ty(read_ul32(n)))
    }
}

fn group(sources: &mut [Source<'_>], timer: &Timer) -> Result<(Vec<Record>, Vec<Record>), String> {
    let t = timer.child("group_types");
    let count: usize = sources.iter().map(|s| s.digests.len()).sum();
    // Both a vertex ID and a hash slot number must fit in 32 bits.
    // DigestMap allocates at most two slots per input record.
    if count > u32::MAX as usize / 2 {
        return Err("too many input types".into());
    }

    // A flat vertex ID preserves source order. Give each source a
    // page-aligned range so we can look up a digest in constant time
    // without copying the file arrays into a second, flat array. With
    // at most 65535 modules the gaps fit easily in the remaining space.
    const PAGE: usize = 256;
    let mut next = 0;
    for source in sources.iter_mut() {
        source.start = next;
        next += source.digests.len().next_multiple_of(PAGE) as u32;
    }

    // Usually records were hashed in input order, so the local-to-digest
    // map is the identity. Reuse its storage for the hash slots. Forward
    // references and LF_ENDPRECOMP can make the two orders differ.
    let mut slots: Vec<_> = sources
        .par_iter_mut()
        .map(|s| {
            if s.indices.slots.iter().copied().eq(FIRST..FIRST + s.digests.len() as u32) {
                std::mem::take(&mut s.indices.slots)
            } else {
                vec![0; s.digests.len()]
            }
        })
        .collect();

    // The same types recur in many object files. Size the table for
    // the distinct types, which can be a small fraction of the input.
    let estimate = sources
        .par_iter()
        .fold(HyperLogLog::default, |mut sketch, s| {
            sketch.extend(s.digests.iter().map(U64::get));
            sketch
        })
        .reduce(HyperLogLog::default, |a, b| a.merged(&b))
        .cardinality() as usize;

    let mut pages = Vec::new();
    extend_batches(&mut pages, sources.iter().map(|s| s.digests.chunks(PAGE)));
    let digest_at = |i: u32| Digest::from_u64(pages[i as usize / PAGE][i as usize % PAGE].get());
    let mut insert = |n| {
        let groups = icf::DigestMap::new(n);
        sources.par_iter().zip(&mut slots).try_for_each(|(s, slots)| {
            for (j, (&digest, slot)) in s.digests.iter().zip(slots).enumerate() {
                let id = s.start + j as u32;
                let hash = Digest::from_u64(digest.get());
                *slot = groups.try_insert(hash, id, digest_at, |i| i)?.0 as u32;
            }
            Some(())
        })?;
        Some(groups.finish())
    };
    // An underestimate must never affect the result. Retry with the
    // upper bound if even the spare slots were used up.
    let groups = insert(estimate.min(count)).unwrap_or_else(|| insert(count).unwrap());
    drop(pages);
    drop(t);

    // Keep the winners in input order in each stream. Collect batches
    // so that Rayon doesn't concatenate the records on one thread.
    let t = timer.child("assign_type_indices");
    let (types, ids): (Vec<_>, Vec<_>) = sources
        .par_iter_mut()
        .zip(&slots)
        .enumerate()
        .try_fold(
            || (Vec::new(), Vec::new()),
            |(mut types, mut ids), (i, (s, slots))| {
                s.digests = Cow::default();
                s.for_each_record(i, slots.len(), |j, record| {
                    let slot = slots[j];
                    if groups.get(slot as usize) == s.start + j as u32 {
                        if record.is_from_ipi()
                            || type_records::is_id(read_ul16(&s.input.data(record)[2..]))
                        {
                            ids.push((record, slot));
                        } else {
                            types.push((record, slot));
                        }
                    }
                })?;
                Ok((types, ids))
            },
        )
        .collect::<Result<_, String>>()?;

    // Give each batch its range of indices. Copy the records directly
    // into the final array while updating the hash slots in parallel.
    let assign = |batches: Vec<Vec<(Record, u32)>>| {
        let mut next = FIRST;
        let batches = batches.into_iter().map(|batch| {
            let start = next;
            next += batch.len() as u32;
            (start..next).zip(batch).map(|(i, (record, slot))| {
                groups.set(slot as usize, i);
                record
            })
        });
        let mut records = Vec::new();
        extend_batches(&mut records, batches);
        records
    };
    let pair = (assign(types), assign(ids));
    drop(t);

    let _t = timer.child("resolve_type_maps");
    sources.par_iter_mut().zip(slots).for_each(|(s, mut slots)| {
        for slot in &mut slots {
            *slot = groups.get(*slot as usize);
        }
        if s.indices.slots.is_empty() {
            s.indices.slots = slots;
        } else {
            for id in &mut s.indices.slots {
                if *id >= FIRST {
                    *id = slots[(*id - FIRST) as usize];
                }
            }
        }
    });
    drop(groups);
    Ok(pair)
}

/// Each index, in order, names a record in the table. The secondary
/// hash stream stores a hash for each record and a sparse index mapping
/// some type indices to byte offsets.
struct Stream {
    records: Vec<Record>,
    size: u32,
    index_offsets: Vec<u8>,
    // Output byte offset of every BATCH_SIZE-th record, relative to
    // the end of the stream header. Used to partition the output.
    batches: Vec<u64>,
}

const BATCH_SIZE: usize = 1024;
const HEADER: usize = 56;
const NUM_BUCKETS: u32 = 0x3ffff;

impl Stream {
    fn new(records: Vec<Record>) -> Result<Self, String> {
        let mut batches: Vec<u64> = records
            .par_chunks(BATCH_SIZE)
            .map(|batch| batch.iter().map(|r| u64::from(r.size())).sum())
            .collect();
        let size =
            u32::try_from(assign_offsets(&mut batches)).map_err(|_| "type stream exceeds 4 GiB")?;

        // MSVC indexes the first record starting in each 8 KiB page.
        // At a batch boundary, look back one record to see if its page
        // already has an index entry.
        let index_offsets = records
            .par_chunks(BATCH_SIZE)
            .zip(&batches)
            .enumerate()
            .fold(Vec::new, |mut out, (i, (batch, &start))| {
                let base = i * BATCH_SIZE;
                let mut pos = start as u32;
                let mut prev = if base == 0 { u32::MAX } else { pos - records[base - 1].size() };
                for (j, r) in batch.iter().enumerate() {
                    if pos / 8192 != prev / 8192 {
                        out.u32(FIRST + (base + j) as u32);
                        out.u32(pos);
                    }
                    prev = pos;
                    pos += r.size();
                }
                out
            })
            .flatten_iter()
            .collect();
        Ok(Self { records, size, index_offsets, batches })
    }

    fn sizes(&self) -> Result<(usize, usize), String> {
        let size = self.size.checked_add(HEADER as u32).ok_or("type stream is too large")?;
        let hash_bytes = self.records.len() as u32 * 4;
        let hash_size = hash_bytes
            .checked_add(self.index_offsets.len() as u32)
            .ok_or("type hash stream is too large")?;
        if size as usize > isize::MAX as usize || hash_size as usize > isize::MAX as usize {
            return Err("type stream is too large for this host".into());
        }
        Ok((size as usize, hash_size as usize))
    }

    fn write(
        &self,
        table: &Table<'_>,
        hash_stream: u16,
        data: &mut [u8],
        hashes: &mut [u8],
    ) -> Result<(), String> {
        let hash_bytes = self.records.len() as u32 * 4;
        let mut header = Vec::with_capacity(HEADER);
        header.u32(20040203); // PdbTpiV80
        header.u32(HEADER as u32);
        header.u32(FIRST);
        header.u32(FIRST + self.records.len() as u32);
        header.u32(self.size);
        header.u16(if self.records.is_empty() { u16::MAX } else { hash_stream });
        header.u16(u16::MAX); // No auxiliary hash stream.
        header.u32(4);
        header.u32(NUM_BUCKETS);
        header.u32(0);
        header.u32(hash_bytes);
        header.u32(hash_bytes);
        header.u32(self.index_offsets.len() as u32);
        header.u32(hashes.len() as u32);
        header.u32(0); // No hash adjustments.

        data[..HEADER].copy_from_slice(&header);

        let (keys, offsets) = hashes.split_at_mut(hash_bytes as usize);
        offsets.copy_from_slice(&self.index_offsets);
        let blocks = split_at_offsets(&mut data[HEADER..], &self.batches);
        let unknown = Mutex::new(BTreeSet::new());
        self.records
            .par_chunks(BATCH_SIZE)
            .zip(blocks)
            .zip(keys.par_chunks_mut(BATCH_SIZE * 4))
            .try_for_each(|((ids, mut dst), keys)| -> Result<(), String> {
                for (&id, key) in ids.iter().zip(keys.as_chunks_mut::<4>().0) {
                    let src = table.data(id);
                    let (record, rest) = dst.split_at_mut(id.size() as usize);
                    dst = rest;
                    copy_record(record, src);
                    let map = &table.maps[id.file as usize];
                    // Report unknown leaves once per kind across all objects.
                    if let Remap::Unknown(leaf) = type_records::visit(src, |off, n, space| {
                        write_ul32(&mut record[off..], map.lookup(n, space));
                    })
                    .ok_or("malformed CodeView type record")?
                    {
                        unknown.lock().unwrap().insert(leaf);
                    }
                    let hash =
                        type_records::hash(record).ok_or("malformed CodeView type record")?;
                    *key = (hash % NUM_BUCKETS).to_le_bytes();
                }
                Ok(())
            })?;
        for leaf in unknown.into_inner().unwrap() {
            warn!("unknown CodeView type {leaf:#x}, copying it without remapping type indices");
        }
        Ok(())
    }
}

pub(super) fn merge<'a>(
    modules: &[Module<'a>],
    output: &Path,
    timer: &Timer,
) -> Result<(Types<'a>, Vec<TypeMap>), String> {
    let t = timer.child("hash_types");
    let (mut sources, module_sources) = load_sources(modules, output)?;
    drop(t);
    let (types, ids) = group(&mut sources, timer)?;
    #[cfg(windows)]
    crate::input_files::close_files();
    let _t = timer.child("layout_types");
    let (inputs, source_maps): (Vec<_>, Vec<_>) =
        sources.into_par_iter().map(|s| (s.input, (Arc::new(s.indices), s.prefix))).unzip();
    let no_functions = Arc::new(Vec::new());
    let maps = source_maps
        .iter()
        .map(|(indices, prefix)| TypeMap {
            indices: indices.clone(),
            prefix: prefix.map(|i| source_maps[i].0.clone()),
            functions: no_functions.clone(),
        })
        .collect();
    let table = Table { inputs, maps };
    let tpi = Stream::new(types)?;
    let functions = Arc::new(ids.par_iter().map(|&r| table.function_type(r)).collect::<Vec<_>>());
    let ipi = Stream::new(ids)?;
    let maps = module_sources
        .into_iter()
        .map(|i| TypeMap { functions: functions.clone(), ..table.maps[i].clone() })
        .collect();
    Ok((Types { table, tpi, ipi }, maps))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Merged {
        tpi: Vec<u8>,
        ipi: Vec<u8>,
        tpi_hash: Vec<u8>,
        ipi_hash: Vec<u8>,
        maps: Vec<TypeMap>,
    }

    fn merge(modules: &[Module<'_>]) -> Result<Merged, String> {
        let timer = mold_common::perf::Timers::disabled().start("pdb_types");
        let (types, maps) = super::merge(modules, Path::new("test.pdb"), &timer)?;
        let mut sizes = [0; IPI_HASH as usize + 1];
        types.set_sizes(&mut sizes)?;
        let mut streams = sizes.map(|n| vec![0; n]);
        types.write(&mut streams.each_mut().map(Vec::as_mut_slice))?;
        let [_, _, tpi, _, ipi, tpi_hash, ipi_hash] = streams;
        Ok(Merged { tpi, ipi, tpi_hash, ipi_hash, maps })
    }

    fn module(data: &[u8]) -> Module<'_> {
        Module {
            name: b"source.obj",
            archive: None,
            types: Some(data),
            hashes: None,
            symbols: vec![],
            old_fpo: vec![],
            first_contribution: None,
        }
    }

    fn record(data: &mut Vec<u8>, kind: u16, fields: &[u32]) {
        data.u16((fields.len() * 4 + 2) as u16);
        data.u16(kind);
        for &v in fields {
            data.u32(v);
        }
    }

    fn types() -> Vec<u8> {
        let mut obj = 4u32.to_le_bytes().to_vec();
        record(&mut obj, 0x1201, &[0]); // LF_ARGLIST
        record(&mut obj, 0x1008, &[0x74, 0, FIRST]); // int ()
        record(&mut obj, LF_FUNC_ID, &[0, FIRST + 1, b'f' as u32]);
        obj
    }

    // LLVM's GloballyHashedType::hashType for the three records in types().
    #[rustfmt::skip]
    const HASHES: &[u8] = &[
        0xc5, 0xc9, 0x33, 0x01, 0, 0, 2, 0,
        0xaf, 0xf8, 0x1b, 0x6a, 0xe4, 0x60, 0xd9, 0x08,
        0x59, 0xc8, 0x00, 0xb0, 0x20, 0x5b, 0xf3, 0xf8,
        0x50, 0xd3, 0xa3, 0xc8, 0x27, 0x31, 0x9d, 0xd4,
    ];

    #[test]
    fn clang_global_hashes() {
        let data = types();
        let mut source = Source::default();
        source.read(&data[4..], None, &TypeHasher::Blake3).unwrap();
        let hashes = debug_hashes(HASHES).unwrap();
        assert_eq!(source.digests, hashes);

        let mut v1 = HASHES.to_vec();
        v1[4] = 1;
        assert!(debug_hashes(&v1).is_none());
        v1.push(4); // Only the last record is an ID.
        assert_eq!(debug_hashes(&v1), Some(hashes));
        for i in [0, 4, 6] {
            let mut invalid = HASHES.to_vec();
            invalid[i] ^= 0xff;
            assert!(debug_hashes(&invalid).is_none());
        }
    }

    #[test]
    fn mismatched_hash_count() {
        let data = types();
        let mut m = module(&data);
        m.hashes = Some(&HASHES[..24]);
        assert!(merge(&[m]).is_err());

        let mut m = module(&data[..28]);
        m.hashes = Some(HASHES);
        assert!(merge(&[m]).is_err());
    }

    #[test]
    fn type_server_record_offsets() {
        // The first ID starts after its own stream header even when
        // there are no TPI records.
        for with_types in [true, false] {
            let mut obj = if with_types { types() } else { 4u32.to_le_bytes().to_vec() };
            record(&mut obj, 0x1605, &[0, b'x' as u32]); // LF_STRING_ID
            let pdb = merge(&[module(&obj)]).unwrap();
            let mut source = Source::default();
            let hasher = TypeHasher::SipHash([0; 16]);
            source.read_stream(&pdb.tpi, &hasher).unwrap();
            source.indices.first_id = Some(source.indices.slots.len());
            source.read_stream(&pdb.ipi, &hasher).unwrap();
            source.input.data = Cow::Borrowed(&pdb.tpi);
            source.input.ids = pdb.ipi;
            let timer = mold_common::perf::Timers::disabled().start("group");
            let (types, ids) = group(std::slice::from_mut(&mut source), &timer).unwrap();
            let contents = |r: &Record| source.input.data(*r);
            assert_eq!(
                types.iter().flat_map(contents).copied().collect::<Vec<_>>(),
                &pdb.tpi[HEADER..]
            );
            assert_eq!(
                ids.iter().flat_map(contents).copied().collect::<Vec<_>>(),
                &source.input.ids[HEADER..]
            );
        }
    }

    #[test]
    fn mixed_type_and_id_streams() {
        let a = types();
        let mut b = 4u32.to_le_bytes().to_vec();
        record(&mut b, 0x1605, &[0, b'x' as u32]); // LF_STRING_ID
        record(&mut b, 0x1201, &[0]);
        record(&mut b, 0x1008, &[0x74, 0, FIRST + 1]);
        record(&mut b, LF_FUNC_ID, &[0, FIRST + 2, b'f' as u32]);
        let mut first = module(&a);
        first.hashes = Some(HASHES);
        let merged = merge(&[first, module(&b)]).unwrap();
        assert_eq!(&merged.tpi[HEADER..], &a[4..28]);
        assert_eq!(read_ul32(&merged.ipi[12..]), FIRST + 2);
        assert_eq!(merged.maps[1].ty(FIRST + 2), FIRST + 1);
        assert_eq!(merged.maps[1].id(FIRST + 3), FIRST);
        assert_eq!(merged.maps[1].function_type(FIRST + 3), FIRST + 1);
        assert_eq!(merged.maps[1].function_type(FIRST), NOT_TRANSLATED);
        assert_eq!(read_ul32(&merged.tpi_hash), 0x32484);
        assert_eq!(read_ul32(&merged.tpi_hash[4..]), 0x27ee9);
        assert_eq!(read_ul32(&merged.tpi_hash[8..]), FIRST);
        assert_eq!(read_ul32(&merged.tpi_hash[12..]), 0);
    }

    #[test]
    fn duplicate_types_within_one_source() {
        let mut obj = types();
        record(&mut obj, 0x1201, &[0]);
        record(&mut obj, 0x1008, &[0x74, 0, FIRST + 3]);
        record(&mut obj, LF_FUNC_ID, &[0, FIRST + 4, b'f' as u32]);
        let pdb = merge(&[module(&obj), module(&obj)]).unwrap();
        assert_eq!(&pdb.tpi[HEADER..], &obj[4..28]);
        assert_eq!(&pdb.ipi[HEADER..], &obj[28..44]);
        for map in &pdb.maps {
            assert_eq!(map.ty(FIRST + 3), FIRST);
            assert_eq!(map.ty(FIRST + 4), FIRST + 1);
            assert_eq!(map.id(FIRST + 5), FIRST);
        }
    }

    #[test]
    fn parallel_type_order() {
        // A shared prefix and overlapping ranges of function IDs. The
        // ranges cross output batch boundaries and several hash pages.
        let objects = (0..64)
            .map(|i| {
                let mut obj = types();
                for j in 0..48 {
                    let n = 32 * i + j;
                    let name = [b'f', b'A' + (n / 64) as u8, b'!' + (n % 64) as u8, 0];
                    record(&mut obj, LF_FUNC_ID, &[0, FIRST + 1, u32::from_le_bytes(name)]);
                }
                obj
            })
            .collect::<Vec<_>>();
        let modules = objects.iter().map(|obj| module(obj)).collect::<Vec<_>>();
        let link = |threads| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            pool.install(|| merge(&modules).unwrap())
        };
        let single = link(1);
        let parallel = link(4);
        assert_eq!(single.tpi, parallel.tpi);
        assert_eq!(single.ipi, parallel.ipi);
        assert_eq!(single.tpi_hash, parallel.tpi_hash);
        assert_eq!(single.ipi_hash, parallel.ipi_hash);
        for (i, map) in parallel.maps.iter().enumerate() {
            assert_eq!(map.id(FIRST + 3), FIRST + 1 + 32 * i as u32);
            assert_eq!(map.function_type(FIRST + 3), FIRST + 1);
        }
    }

    #[test]
    fn precompiled_header_after_user() {
        let mut header = types();
        record(&mut header, LF_ENDPRECOMP, &[123]);
        let mut user = 4u32.to_le_bytes().to_vec();
        record(&mut user, LF_PRECOMP, &[FIRST, 3, 123, 0]);
        record(&mut user, 0x1002, &[FIRST + 1, 0x1000c]); // LF_POINTER
        let pdb = merge(&[module(&user), module(&header)]).unwrap();
        assert_eq!(pdb.maps[0].ty(FIRST + 3), FIRST + 2);
        assert_eq!(pdb.maps[0].function_type(FIRST + 2), FIRST + 1);
        assert_eq!(read_ul32(&pdb.tpi[12..]), FIRST + 3);
        assert_eq!(read_ul16(&pdb.tpi[HEADER + 26..]), 0x1002);

        // A later object with .debug$H must also match the PCH's types.
        let obj = types();
        let mut clang = module(&obj);
        clang.hashes = Some(HASHES);
        let mixed = merge(&[module(&user), module(&header), clang]).unwrap();
        assert_eq!(mixed.tpi, pdb.tpi);
        assert_eq!(mixed.ipi, pdb.ipi);
    }

    #[test]
    fn forward_reference() {
        let mut obj = 4u32.to_le_bytes().to_vec();
        record(&mut obj, 0x1008, &[0x74, 0, FIRST + 1]);
        record(&mut obj, 0x1201, &[0]);
        let pdb = merge(&[module(&obj)]).unwrap();
        assert_eq!(pdb.maps[0].ty(FIRST), FIRST + 1);
        assert_eq!(pdb.maps[0].ty(FIRST + 1), FIRST);
        assert_eq!(&pdb.tpi[HEADER..], &types()[4..28]);
    }

    #[test]
    fn reference_positions_are_significant() {
        // The list of child digests is the same but the arguments
        // reference a pointer type in different positions.
        let mut data = 4u32.to_le_bytes().to_vec();
        record(&mut data, 0x1002, &[0x74, 0x1000c]);
        record(&mut data, 0x1201, &[2, FIRST, 0]);
        record(&mut data, 0x1201, &[2, 0, FIRST]);
        record(&mut data, 0x1201, &[2, FIRST, 0]);
        let pdb = merge(&[module(&data)]).unwrap();
        let map = &pdb.maps[0];
        assert_ne!(map.ty(FIRST + 1), map.ty(FIRST + 2));
        assert_eq!(map.ty(FIRST + 1), map.ty(FIRST + 3));
    }

    #[test]
    fn shared_forward_reference() {
        // Two procedures depend on the same argument list. When it is
        // seen, the most recently deferred procedure is emitted first.
        let mut a = 4u32.to_le_bytes().to_vec();
        record(&mut a, 0x1008, &[0x74, 0x10000, FIRST + 2]);
        record(&mut a, 0x1008, &[0x75, 0x10000, FIRST + 2]);
        record(&mut a, 0x1201, &[1, 0x74]);
        record(&mut a, 0x1002, &[FIRST, 0x1000c]);

        // The same records in a different order and a third set where
        // only the argument type differs, two edges below the pointer.
        let make = |arg| {
            let mut b = 4u32.to_le_bytes().to_vec();
            record(&mut b, 0x1201, &[1, arg]);
            record(&mut b, 0x1008, &[0x74, 0x10000, FIRST]);
            record(&mut b, 0x1002, &[FIRST + 1, 0x1000c]);
            record(&mut b, 0x1008, &[0x75, 0x10000, FIRST]);
            b
        };
        let b = make(0x74);
        let c = make(0x75);
        let pdb = merge(&[module(&a), module(&b), module(&c)]).unwrap();
        let indices = |i: usize| [0, 1, 2, 3].map(|n| pdb.maps[i].ty(FIRST + n) - FIRST);
        assert_eq!(indices(0), [2, 1, 0, 3]);
        assert_eq!(indices(1), [0, 2, 3, 1]);
        assert_eq!(indices(2), [4, 5, 6, 7]);
    }

    #[test]
    fn maximum_padded_record_size() {
        let mut obj = 4u32.to_le_bytes().to_vec();
        obj.u16(65532);
        obj.u16(0x1605); // LF_STRING_ID
        obj.u32(0);
        obj.resize(4 + 65533, b'x');
        obj.push(0);
        let pdb = merge(&[module(&obj)]).unwrap();
        let record = &pdb.ipi[HEADER..];
        assert_eq!(record.len(), 65536);
        assert_eq!(read_ul16(record), 65534);
        assert_eq!(&record[65534..], &[0xf2, 0xf1]);

        write_ul16(&mut obj[4..], u16::MAX);
        obj.resize(4 + 65537, 0);
        assert!(merge(&[module(&obj)]).is_err());
    }

    #[test]
    fn index_offsets() {
        // A 12-byte record straddles the first page boundary. The second
        // batch starts mid-page and the third starts at a page boundary.
        let mut obj = 4u32.to_le_bytes().to_vec();
        for i in 0..2049 {
            record(&mut obj, 0x1605, &[0, i]);
        }
        let pdb = merge(&[module(&obj)]).unwrap();
        assert_eq!(&pdb.ipi[HEADER..], &obj[4..]);
        let offsets = &pdb.ipi_hash[2049 * 4..];
        assert_eq!(offsets.len(), 4 * 8);
        for (i, &slot) in [0, 683, 1366, 2048].iter().enumerate() {
            assert_eq!(read_ul32(&offsets[i * 8..]), FIRST + slot);
            assert_eq!(read_ul32(&offsets[i * 8 + 4..]), slot * 12);
        }
    }

    #[test]
    fn unknown_type_records() {
        // The two pointer types merge. Only the known argument list's
        // reference to the second pointer should be rewritten.
        let mut obj = 4u32.to_le_bytes().to_vec();
        record(&mut obj, 0x1002, &[0x74, 0x1000c]); // LF_POINTER
        let start = obj.len();
        record(&mut obj, 0x1002, &[0x74, 0x1000c]);
        record(&mut obj, 0x7f01, &[FIRST + 1]);
        record(&mut obj, 0x1203, &[0x7f02, FIRST + 1]); // LF_FIELDLIST
        let mut expected = obj[start..].to_vec();
        record(&mut obj, 0x1201, &[1, FIRST + 1]); // LF_ARGLIST
        record(&mut expected, 0x1201, &[1, FIRST]);
        let pdb = merge(&[module(&obj)]).unwrap();
        assert_eq!(&pdb.tpi[HEADER..], expected);
    }

    #[test]
    fn bad_type_records() {
        let mut obj = 4u32.to_le_bytes().to_vec();
        record(&mut obj, 0x1002, &[FIRST, 0x1000c]); // cycle
        assert!(merge(&[module(&obj)]).is_err());
        obj.truncate(4);
        record(&mut obj, 0x1201, &[u32::MAX]);
        assert!(merge(&[module(&obj)]).is_err());
        obj.truncate(4);
        record(&mut obj, 0x1203, &[0x150d, 0x74]); // LF_MEMBER missing offset and name
        assert!(merge(&[module(&obj)]).is_err());
        for n in 5..obj.len() {
            assert!(merge(&[module(&obj[..n])]).is_err());
        }
    }
}
