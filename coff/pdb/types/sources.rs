//! An object's .debug$T may contain types directly, refer to the types
//! in a precompiled header (.debug$P), or name a compiler PDB (/Zi).
//! A compiler PDB may be shared by many objects. Open a candidate once
//! and give all objects that chose it the same type index map.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use bstr::ByteSlice;
use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::endian::{read_ul16, read_ul32};
use mold_common::icf::{Digest, finish_digest};
use mold_common::siphash::SipHash13_128;
use mold_common::warn;
use rayon::prelude::*;

use super::super::msf::read_stream;
use super::records::{self, LF_ENDPRECOMP, LF_PRECOMP, LF_TYPESERVER2};
use super::{FIRST, Indices, Module, NOT_TRANSLATED, Record, copy_record};
use crate::cmdline::repro;

// Each file has a local type graph. A PCH's records are in a separate
// graph shared by all its users. Keep the original bytes for the output
// pass so we do not copy every occurrence of every type.
#[derive(Default)]
pub(super) struct Source<'a> {
    pub indices: Indices,
    pub prefix: Option<usize>,
    end_pch: Option<(u32, usize)>,
    pub digests: Vec<Digest>,
    offsets: Vec<u32>,
    pub start: u32,
    pub input: Input<'a>,
}

#[derive(Default)]
pub(super) struct Input<'a> {
    data: Cow<'a, [u8]>,
    ids: Vec<u8>,
    first_id: Option<usize>,
}

impl Input<'_> {
    pub fn data(&self, record: Record) -> &[u8] {
        let bytes = if record.from_ipi { &self.ids[..] } else { &self.data[..] };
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

impl Source<'_> {
    pub fn record(&self, file: usize, i: usize) -> Record {
        Record {
            file: file as u16,
            from_ipi: self.input.first_id.is_some_and(|n| i >= n),
            offset: self.offsets[i],
        }
    }

    fn read(
        &mut self,
        mut bytes: &[u8],
        header: usize,
        pch: Option<&Source<'_>>,
        key: &[u8; 16],
    ) -> Result<(), String> {
        let prefix = pch.map_or(&[][..], |s| &s.indices.slots[..self.indices.prefix_len]);
        let end = header + bytes.len();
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
            let offset = (end - bytes.len()) as u32;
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

            let mut next = Some((slot, offset, rec));
            while let Some((slot, offset, rec)) = next {
                let len = rec.len().next_multiple_of(4);
                if scratch.len() < len {
                    scratch.resize(len, 0);
                }
                let buf = &mut scratch[..len];
                copy_record(buf, rec);

                // References to non-primitive types contribute their full
                // digest in field order. Mark the field in the record too,
                // so the argument lists (0,T) and (T,0) stay distinct.
                let mut missing = None;
                let mut hash = SipHash13_128::new(key);
                hash.update_u64(len as u64);
                let ok = records::remap(buf, |index, space| {
                    let Some(child) = self.indices.lookup(prefix, index, space) else {
                        missing = Some(index & 0x7fff_ffff);
                        return 0;
                    };
                    if child < FIRST {
                        return child;
                    }
                    let i = ((index & 0x7fff_ffff) - FIRST) as usize;
                    let source = if i < prefix.len() { pch.unwrap() } else { &*self };
                    source.digests[(child - FIRST) as usize].update(&mut hash);
                    FIRST
                });
                if ok.is_none() {
                    return Err(format!(
                        "unsupported or malformed CodeView type {:#x}",
                        read_ul16(&rec[2..])
                    ));
                }
                if let Some(index) = missing {
                    waiting.entry(index).or_default().push((slot, offset, rec));
                } else {
                    hash.update(buf);
                    self.indices.slots[slot] = FIRST + self.digests.len() as u32;
                    self.digests.push(finish_digest(hash));
                    self.offsets.push(offset);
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

    fn read_stream(&mut self, data: &[u8], key: &[u8; 16]) -> Result<(), String> {
        if data.len() < 20 || read_ul32(&data[8..]) != FIRST {
            return Err("invalid type stream header".into());
        }
        let header = read_ul32(&data[4..]) as usize;
        let end = read_ul32(&data[12..]);
        let bytes = read_ul32(&data[16..]) as usize;
        let records =
            data.get(header..).and_then(|s| s.get(..bytes)).ok_or("truncated type stream")?;
        let first = self.indices.slots.len();
        self.read(records, header, None, key)?;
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

    fn load(data: &[u8], key: &[u8; 16]) -> Result<Source<'static>, String> {
        let mut source = Source::default();
        let tpi = read_stream(data, 2)?;
        source.read_stream(&tpi, key)?;
        source.input.data = Cow::Owned(tpi);
        source.indices.first_id = Some(source.indices.slots.len());
        source.input.first_id = Some(source.digests.len());
        // Some older compiler PDBs have only a type stream.
        if let Ok(ipi) = read_stream(data, 4)
            && !ipi.is_empty()
        {
            source.read_stream(&ipi, key)?;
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
pub(super) fn load<'a>(
    modules: &[Module<'a>],
    output: &Path,
    key: &[u8; 16],
) -> Result<(Vec<Source<'a>>, Vec<usize>), String> {
    let mut jobs = Vec::<(usize, Job<'_>)>::new();
    let mut module_sources = vec![0; modules.len()];
    let mut requests = HashMap::<_, usize>::new();
    let mut servers = Vec::<(usize, Server<'_>)>::new();
    let mut candidates = HashMap::<Guid, Candidates>::new();
    let mut users = Vec::new();

    for (i, module) in modules.iter().enumerate() {
        let data = module.types.unwrap_or_default();
        let mut data = if data.is_empty() {
            data
        } else {
            data.strip_prefix(&4u32.to_le_bytes()).ok_or_else(|| {
                format!("{}: unknown CodeView type signature", display(module.name))
            })?
        };
        let first = data.get(2..4).map_or(0, read_ul16);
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

    let mut sources = jobs
        .into_par_iter()
        .map(|(i, job)| -> Result<Source<'a>, String> {
            let name = display(modules[i].name);
            match job {
                Job::Object(records) => {
                    let mut source = Source::default();
                    source.read(records, 0, None, key).map_err(|e| format!("{name}: {e}"))?;
                    source.input.data = Cow::Borrowed(records);
                    Ok(source)
                }
                Job::Server(id) => match resolved[id] {
                    None => Ok(Source::default()),
                    Some((_, data)) => Ok(Server::load(data, key).unwrap_or_else(|e| {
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
                    .read(user.records, 0, Some(&sources[i]), key)
                    .map_err(|e| format!("{name}: {e}"))?;
                source.input.data = Cow::Borrowed(user.records);
                Ok(source)
            })
            .collect::<Result<Vec<_>, _>>()?;
        sources.extend(extra);
    }
    Ok((sources, module_sources))
}
