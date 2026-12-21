//! An object's .debug$T may contain types directly, refer to the types
//! in a precompiled header (.debug$P), or name a compiler PDB (/Zi).
//! A compiler PDB may be shared by many objects. Read it once per GUID.

use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::endian::{read_ul16, read_ul32, write_ul16};
use mold_common::warn;
use rayon::prelude::*;

use super::super::msf::read_stream;
use super::records::{self, LF_ENDPRECOMP, LF_PRECOMP, LF_TYPESERVER2};
use super::{FIRST, Indices, Interner, Module, NOT_TRANSLATED};

/// The intermediate map of one source. Most compilers emit types in
/// dependency order. When they do not, remember the topological order
/// used while interning to assign PDB indices in that same order.
#[derive(Default)]
pub(super) struct Source {
    pub indices: Indices,
    pub order: Option<Vec<usize>>,
    pub prefix: Option<usize>,
    end_pch: Option<(u32, usize)>,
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

impl Source {
    fn read(&mut self, mut bytes: &[u8], prefix: &[u32], table: &Interner) -> Result<(), String> {
        let mut buf = Vec::new();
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
                // PDB records must be aligned even if the input object
                // omitted the final LF_PAD3, LF_PAD2, LF_PAD1 sequence.
                let len = rec.len().next_multiple_of(4);
                buf.clear();
                buf.extend_from_slice(rec);
                for pad in (1..=len - rec.len()).rev() {
                    buf.push(0xf0 + pad as u8);
                }
                write_ul16(&mut buf, (len - 2) as u16);

                let mut missing = None;
                let ok = records::remap(&mut buf, |index, space| {
                    self.indices.lookup(prefix, index, space).unwrap_or_else(|| {
                        missing = Some(index & 0x7fff_ffff);
                        0
                    })
                });
                if ok.is_none() {
                    return Err(format!(
                        "unsupported or malformed CodeView type {:#x}",
                        read_ul16(&rec[2..])
                    ));
                }
                if let Some(index) = missing {
                    self.order.get_or_insert_with(|| (0..slot).collect());
                    waiting.entry(index).or_default().push((slot, rec));
                } else {
                    self.indices.slots[slot] = table.insert(&buf)?;
                    if let Some(order) = &mut self.order {
                        order.push(slot);
                    }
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

    fn read_stream(&mut self, data: &[u8], table: &Interner) -> Result<(), String> {
        if data.len() < 20 || read_ul32(&data[8..]) != FIRST {
            return Err("invalid type stream header".into());
        }
        let header = read_ul32(&data[4..]) as usize;
        let end = read_ul32(&data[12..]);
        let bytes = read_ul32(&data[16..]) as usize;
        let records =
            data.get(header..).and_then(|s| s.get(..bytes)).ok_or("truncated type stream")?;
        let first = self.indices.slots.len();
        self.read(records, &[], table)?;
        if end.checked_sub(FIRST) != Some((self.indices.slots.len() - first) as u32) {
            return Err("type stream record count mismatch".into());
        }
        Ok(())
    }
}

type Guid = [u8; 16];

struct Server<'a> {
    guid: Guid,
    name: &'a [u8],
    age: u32,
    paths: Vec<PathBuf>,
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

    fn search(&mut self, name: &[u8], object: &[u8], output: &Path) -> Result<(), String> {
        if let Some(path) = crate::cmdline::repro::type_server_path(&self.guid) {
            if self.paths.is_empty() {
                self.paths.push(path);
            }
            return Ok(());
        }
        let filename = name.rsplit(|&c| c == b'/' || c == b'\\').next().unwrap();
        let filename = filename.to_os_str().map_err(|_| "invalid type server file name")?;
        let path = name.to_os_str().map_err(|_| "invalid type server path")?;
        let obj = object.to_os_str().map_err(|_| "invalid object path")?;
        for path in [
            PathBuf::from(path),
            Path::new(obj).with_file_name(filename),
            output.with_file_name(filename),
        ] {
            if !self.paths.contains(&path) {
                self.paths.push(path);
            }
        }
        Ok(())
    }

    // A moved object or archive can have a valid PDB next to it while
    // a new build is still writing the file at the original path. Use
    // only the info stream to select a file before interning any types.
    fn find(&self) -> Result<&'static [u8], String> {
        let mut error = None;
        let mut last = None;
        for path in &self.paths {
            let data = match crate::input_files::read(path) {
                Ok(data) => data,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    error = Some(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            last = Some(data);
            let info = match read_stream(data, 1) {
                Ok(info) => info,
                Err(e) => {
                    error = Some(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            if info.len() >= 28 && info[12..28] == self.guid && read_ul32(&info[8..]) >= self.age {
                crate::cmdline::repro::record_type_server(&self.guid, data);
                return Ok(data);
            }
            error = Some(format!("{} does not match the object file", path.display()));
        }
        // Preserve a mismatched or malformed PDB for a failing link.
        if let Some(data) = last {
            crate::cmdline::repro::record_type_server(&self.guid, data);
        }
        Err(error.unwrap_or_else(|| format!("{} not found", display(self.name))))
    }

    fn load(&self, table: &Interner) -> Result<Source, String> {
        let data = self.find()?;
        let mut source = Source::default();
        // The MSF reader gathers pages into a contiguous buffer.
        // Release the TPI copy before loading the IPI stream.
        source.read_stream(&read_stream(data, 2)?, table)?;
        source.indices.first_id = Some(source.indices.slots.len());
        // Some older compiler PDBs have only a type stream.
        if let Ok(ipi) = read_stream(data, 4)
            && !ipi.is_empty()
        {
            source.read_stream(&ipi, table)?;
        }
        Ok(source)
    }
}

enum Job<'a> {
    Object(&'a [u8]),
    Server(Server<'a>),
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
pub(super) fn load(
    modules: &[Module<'_>],
    output: &Path,
    table: &Interner,
) -> Result<(Vec<Source>, Vec<usize>), String> {
    let mut jobs = Vec::<(usize, Job<'_>)>::new();
    let mut module_sources = vec![0; modules.len()];
    let mut servers = HashMap::<Guid, usize>::new();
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
                let server = Server::parse(next_record(&mut data)?)?;
                let name = server.name;
                let age = server.age;
                let id = *servers.entry(server.guid).or_insert_with(|| {
                    let id = jobs.len();
                    jobs.push((i, Job::Server(server)));
                    id
                });
                let Job::Server(job) = &mut jobs[id].1 else { unreachable!() };
                job.age = job.age.max(age);
                job.search(name, module.archive.unwrap_or(module.name), output)?;
                module_sources[i] = id;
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

    let mut sources = jobs
        .into_par_iter()
        .map(|(i, job)| -> Result<Source, String> {
            let name = display(modules[i].name);
            match job {
                Job::Object(records) => {
                    let mut source = Source::default();
                    source.read(records, &[], table).map_err(|e| format!("{name}: {e}"))?;
                    Ok(source)
                }
                Job::Server(server) => Ok(server.load(table).unwrap_or_else(|e| {
                    warn!("{name}: unable to load type server PDB: {e}");
                    Source::default()
                })),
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
            .map(|user| -> Result<Source, String> {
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
                let prefix = &sources[i].indices.slots[..user.count];
                source.read(user.records, prefix, table).map_err(|e| format!("{name}: {e}"))?;
                Ok(source)
            })
            .collect::<Result<Vec<_>, _>>()?;
        sources.extend(extra);
    }
    Ok((sources, module_sources))
}
