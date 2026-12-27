//! Stream 1 names other streams. The /names stream in turn holds strings
//! referenced by the debug records of individual modules.

use std::path::PathBuf;

use hashbrown::{HashMap, HashSet};
use mold_common::endian::{write_ul16, write_ul32};
use mold_common::warn;
use rayon::prelude::*;

use super::symbols::ModuleData;
use super::{INFO, LINK_INFO, NAMES, WriteBytes, hash_string_v1, jam_crc};

// Both the mapping from names to streams and the table of injected
// sources are linear-probing hash tables. They use 16-bit hashes and
// store two bitmaps followed by the occupied entries in bucket order.
fn table(out: &mut Vec<u8>, entries: &[(u16, u32, Vec<u8>)]) {
    let capacity = (2 * entries.len()).max(2);
    let mut slots = vec![None; capacity];
    let mut present = vec![0; capacity.div_ceil(32)];
    for (hash, key, value) in entries {
        let mut i = *hash as usize % capacity;
        while slots[i].is_some() {
            i = (i + 1) % capacity;
        }
        slots[i] = Some((*key, value));
        present[i / 32] |= 1 << (i % 32);
    }

    out.u32(entries.len() as u32);
    out.u32(capacity as u32);
    out.u32(present.len() as u32);
    for bits in present {
        out.u32(bits);
    }
    out.u32(0); // No deleted slots.
    for (key, value) in slots.into_iter().flatten() {
        out.u32(key);
        out.extend_from_slice(value);
    }
}

fn info(named: &[(Vec<u8>, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.u32(20000404); // VC70
    out.u32(0); // signature
    out.u32(1); // age
    out.extend_from_slice(&[0; 16]); // GUID

    let mut names = Vec::new();
    let mut entries = Vec::new();
    for (name, number) in named {
        let hash = hash_string_v1(name) as u16;
        entries.push((hash, names.len() as u32, number.to_le_bytes().to_vec()));
        names.cstring(name);
    }
    out.u32(names.len() as u32);
    out.extend_from_slice(&names);
    table(&mut out, &entries);
    out.u32(0); // niMac
    out.u32(20140508); // VC140: the IPI stream is present
    out
}

// Both fields are initially zero so the hash can include the info stream.
// The signature is the first four bytes of the GUID on disk.
pub(super) fn set_guid(info: &mut [u8], guid: &[u8; 16]) {
    debug_assert_eq!(info[4..8], [0; 4]);
    debug_assert_eq!(info[12..28], [0; 16]);
    info[4..8].copy_from_slice(&guid[..4]);
    info[12..28].copy_from_slice(guid);
}

// /names and the DBI edit-and-continue names use the same layout. String
// references are offsets from the start of the string data, not ordinals.
pub(super) struct Names<'a> {
    data: Vec<u8>,
    offsets: HashMap<&'a [u8], Offsets>,
}

struct Offsets {
    names: u32,
    dbi: Option<u32>,
}

impl<'a> Names<'a> {
    pub(super) fn new() -> Self {
        Self { data: vec![0], offsets: HashMap::new() }
    }

    fn entry(&mut self, name: &'a [u8]) -> &mut Offsets {
        self.offsets.entry(name).or_insert_with(|| {
            let offset = self.data.len() as u32;
            self.data.cstring(name);
            Offsets { names: offset, dbi: None }
        })
    }

    pub(super) fn insert(&mut self, name: &'a [u8]) -> u32 {
        self.entry(name).names
    }

    // Look up each path once. DBI has its own string table starting at
    // zero and omits Natvis and S_FILESTATIC names. Allocate offsets in
    // each table independently, in order of first use.
    pub(super) fn file_info(&mut self, modules: &'a mut [ModuleData]) -> Vec<u8> {
        let mut out = Vec::new();
        out.u16(modules.len() as u16);
        out.u16(0);
        for i in 0..modules.len() {
            out.u16(i as u16);
        }
        for m in &*modules {
            out.u16(m.num_files as u16);
        }

        let mut files = Vec::new();
        let mut count = 0u16;
        let mut insert = |path: &'a [u8], is_file: bool| {
            let entry = self.entry(path);
            let dbi = is_file.then(|| {
                *entry.dbi.get_or_insert_with(|| {
                    let offset = files.len() as u32;
                    files.cstring(path);
                    count = count.saturating_add(1);
                    offset
                })
            });
            (entry.names, dbi)
        };
        let mut emit = |(name, dbi)| {
            if let Some(offset) = dbi {
                out.u32(offset);
            }
            name
        };

        // A second lookup only pays off for large numbers of references.
        let batches = ModuleData::batches(modules, 131072, |m| m.num_files);
        if batches.len() == 1 {
            for m in batches.into_iter().flatten() {
                m.fix_strings(|path, file| emit(insert(path, file)));
            }
        } else {
            // Give repeated references a batch-local ID. A path may occur
            // in S_FILESTATIC before it appears in the checksum table.
            let batches: Vec<_> = batches
                .into_par_iter()
                .map(|batch| {
                    let mut seen = HashMap::new();
                    let mut paths = Vec::new();
                    let mut local = |path, file| {
                        *seen.entry((path, file)).or_insert_with(|| {
                            let id = paths.len() as u32;
                            paths.push((path, file));
                            id
                        })
                    };
                    let slots: Vec<_> =
                        batch.iter_mut().map(|m| m.fix_strings(&mut local)).collect();
                    (paths, slots)
                })
                .collect();
            for (paths, slots) in batches {
                let offsets: Vec<_> =
                    paths.into_iter().map(|(path, file)| insert(path, file)).collect();
                for (_, id) in slots.into_iter().flatten() {
                    *id = emit(offsets[*id as usize]);
                }
            }
        }
        write_ul16(&mut out[2..], count);
        out.extend_from_slice(&files);
        out.align4();
        out
    }

    fn into_table(self) -> StringTable {
        StringTable { data: self.data, count: self.offsets.len() }
    }

    pub(super) fn build(
        self,
        first_source: usize,
        modules: &mut [ModuleData],
        natvis: &[PathBuf],
    ) -> Result<(NamedStreams, Vec<u8>), String> {
        let mut named =
            vec![(b"/LinkInfo".to_vec(), LINK_INFO.into()), (b"/names".to_vec(), NAMES.into())];
        let normalized: Vec<_> = natvis
            .iter()
            .map(|p| {
                p.as_os_str()
                    .as_encoded_bytes()
                    .iter()
                    .map(|&b| if b == b'/' { b'\\' } else { b.to_ascii_lowercase() })
                    .collect()
            })
            .collect();
        let mut names = self;
        let sources = sources(first_source, natvis, &normalized, &mut names, &mut named)?;
        let files = names.file_info(modules);
        let streams =
            NamedStreams { info: info(&named), names: names.into_table(), first_source, sources };
        Ok((streams, files))
    }

    // The small DBI table has only the PDB file name.
    pub(super) fn finish(self) -> Vec<u8> {
        let table = self.into_table();
        let mut out = vec![0; table.size()];
        table.write(&mut out);
        out
    }
}

// Once all string offsets have been assigned, only the strings themselves
// are needed. Build the on-disk hash table in place in the zero-filled MSF.
struct StringTable {
    data: Vec<u8>,
    count: usize,
}

impl StringTable {
    fn size(&self) -> usize {
        20 + self.data.len() + 4 * (2 * self.count + 1)
    }

    fn write(self, out: &mut [u8]) {
        write_ul32(out, 0xeffe_effe);
        write_ul32(&mut out[4..], 1); // hash version
        write_ul32(&mut out[8..], self.data.len() as u32);
        let (strings, rest) = out[12..].split_at_mut(self.data.len());
        strings.copy_from_slice(&self.data);

        let capacity = 2 * self.count + 1;
        write_ul32(rest, capacity as u32);
        let (buckets, end) = rest[4..].split_at_mut(4 * capacity);
        write_ul32(end, self.count as u32);
        let (slots, _) = buckets.as_chunks_mut::<4>();

        // Insert in string table order, so collisions are deterministic.
        let mut off = 1u32;
        for name in self.data[1..].split(|&b| b == 0).take(self.count) {
            let mut i = hash_string_v1(name) as usize % capacity;
            while slots[i] != [0; 4] {
                i = (i + 1) % capacity;
            }
            slots[i] = off.to_le_bytes();
            off += name.len() as u32 + 1;
        }
    }
}

// Each /natvis file gets a stream named after its case-folded Windows path
// and an entry in /src/headerblock. The latter uses indices into /names.
const SOURCE_VERSION: u32 = 19980827;

fn sources<'a>(
    first: usize,
    paths: &'a [PathBuf],
    normalized: &'a [Vec<u8>],
    names: &mut Names<'a>,
    named: &mut Vec<(Vec<u8>, u32)>,
) -> Result<Vec<Vec<u8>>, String> {
    let mut streams = Vec::new();
    let empty = names.insert(b"");
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for (path, key) in paths.iter().zip(normalized) {
        if !seen.insert(key) {
            continue;
        }
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(err) => {
                warn!("cannot read Natvis file {}: {err}", path.display());
                continue;
            }
        };
        let size = u32::try_from(data.len()).map_err(|_| "Natvis file too large")?;
        let filename = names.insert(path.as_os_str().as_encoded_bytes());
        let virtual_name = names.insert(key);
        let mut entry = Vec::with_capacity(40);
        entry.u32(40);
        entry.u32(SOURCE_VERSION);
        entry.u32(jam_crc(&data));
        entry.u32(size);
        entry.u32(filename);
        entry.u32(empty); // no object file
        entry.u32(virtual_name);
        entry.resize(40, 0);
        entries.push((virtual_name as u16, virtual_name, entry));

        let mut name = b"/src/files/".to_vec();
        name.extend_from_slice(key);
        named.push((name, (first + streams.len()) as u32));
        streams.push(data);
    }
    if !entries.is_empty() {
        let mut header = vec![0; 64];
        table(&mut header, &entries);
        let size = u32::try_from(header.len()).map_err(|_| "too many Natvis files")?;
        write_ul32(&mut header, SOURCE_VERSION);
        write_ul32(&mut header[4..], size);
        named.push((b"/src/headerblock".to_vec(), (first + streams.len()) as u32));
        streams.push(header);
    }
    Ok(streams)
}

// Stream numbers for the embedded files and /src/headerblock follow
// the module streams. Keep the original Natvis bytes used for the CRCs.
pub(super) struct NamedStreams {
    info: Vec<u8>,
    names: StringTable,
    first_source: usize,
    sources: Vec<Vec<u8>>,
}

impl NamedStreams {
    pub(super) fn add_sizes(&self, lengths: &mut Vec<usize>) {
        debug_assert_eq!(lengths.len(), self.first_source);
        lengths[INFO] = self.info.len();
        lengths[NAMES as usize] = self.names.size();
        lengths.extend(self.sources.iter().map(Vec::len));
    }

    pub(super) fn write(self, streams: &mut [&mut [u8]]) {
        streams[INFO].copy_from_slice(&self.info);
        self.names.write(streams[NAMES as usize]);
        for (dst, data) in streams[self.first_source..].iter_mut().zip(self.sources) {
            dst.copy_from_slice(&data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_common::endian::read_ul32;

    #[test]
    fn name_hash() {
        // Include all four possible tail lengths.
        assert_eq!(hash_string_v1(b""), 0x20240400);
        assert_eq!(hash_string_v1(b"/LinkInfo"), 0x282209ed);
        assert_eq!(hash_string_v1(b"/names"), 0x6d6cfc21);
        assert_eq!(hash_string_v1(b"aaa"), 0x20244508);
    }

    #[test]
    fn collision() {
        let mut names = Names::new();
        assert_eq!(names.insert(b"A"), 1);
        assert_eq!(names.insert(b"a"), 3);
        assert_eq!(names.insert(b"A"), 1);
        let stream = names.finish();
        assert_eq!(&stream[12..17], b"\0A\0a\0");
        assert_eq!(read_ul32(&stream[17..]), 5);
        let idx = hash_string_v1(b"a") as usize % 5;
        assert_eq!(read_ul32(&stream[21 + 4 * idx..]), 1);
        assert_eq!(read_ul32(&stream[21 + 4 * ((idx + 1) % 5)..]), 3);
    }
}
