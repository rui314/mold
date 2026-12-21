//! CodeView type merging. A type record may refer to earlier records
//! in the same file. We intern the records of each file in dependency
//! order, replacing each reference by the ID of the referenced record
//! in a shared table. Files can run in parallel, and comparing the bytes
//! of two rewritten records suffices to check structural equality.
//!
//! The IDs that interning assigns are temporary. Once all files have
//! finished we assign the PDB indices in input order, then write types
//! and IDs to their respective streams in parallel.

use std::path::Path;
use std::sync::{Arc, Mutex};

use hashbrown::{HashTable, hash_table::Entry};
use mold_common::endian::{read_ul16, read_ul32};
use mold_common::output_file::split_at_offsets;
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use super::{IPI_HASH, Module, TPI_HASH, WriteBytes};
use records::{LF_FUNC_ID, LF_MFUNC_ID, Space};

mod records;
mod sources;

pub(super) use records::numeric_size;

/// Smaller indices encode primitive types directly.
const FIRST: u32 = 0x1000;
const NOT_TRANSLATED: u32 = 7;

pub(super) struct Types {
    pub tpi: Vec<u8>,
    pub ipi: Vec<u8>,
    pub tpi_hash: Vec<u8>,
    pub ipi_hash: Vec<u8>,
    pub maps: Vec<TypeMap>,
}

/// In an object file one sequence numbers both types and IDs. A PDB
/// type server has two sequences, both starting at 0x1000. Keep their
/// mappings in one vector with a boundary at the first ID.
#[derive(Default)]
struct Indices {
    values: Vec<u32>,
    first_id: Option<usize>,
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
        self.values.get(slot).copied().filter(|&v| v != 0)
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
        let prefix = self.prefix.as_ref().map_or(&[][..], |p| p.values.as_slice());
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

// Interner keys are variable-sized, aligned CodeView records packed in
// one buffer per shard. Each hash table slot holds only a record number.
const SHARDS: usize = 1024;

#[derive(Default)]
struct Shard {
    table: HashTable<u32>,
    records: Vec<Record>,
    bytes: Vec<u8>,
}

// Retain the CodeView record prefix beside the offset so assigning a
// type index in input order does not have to touch the variable data.
struct Record {
    offset: u32,
    len: u16, // Excludes the length field itself.
    kind: u16,
    index: u32,
}

impl Record {
    fn size(&self) -> u32 {
        u32::from(self.len) + 2
    }

    fn data<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[self.offset as usize..][..self.size() as usize]
    }
}

impl Shard {
    fn insert(&mut self, hash: u64, bytes: &[u8]) -> Result<u32, String> {
        let get = |n: u32| self.records[n as usize].data(&self.bytes);
        match self.table.entry(hash, |&n| get(n) == bytes, |&n| xxh3_64(get(n))) {
            Entry::Occupied(entry) => Ok(*entry.get()),
            Entry::Vacant(entry) => {
                let n = self.records.len();
                if n >= ((u32::MAX - FIRST) as usize) / SHARDS
                    || self.bytes.len() > u32::MAX as usize - bytes.len()
                {
                    return Err("too many CodeView types".into());
                }
                self.records.push(Record {
                    offset: self.bytes.len() as u32,
                    len: read_ul16(bytes),
                    kind: read_ul16(&bytes[2..]),
                    index: 0,
                });
                self.bytes.extend_from_slice(bytes);
                entry.insert(n as u32);
                Ok(n as u32)
            }
        }
    }
}

struct Interner(Vec<Mutex<Shard>>);

impl Interner {
    fn new() -> Self {
        Self((0..SHARDS).map(|_| Mutex::default()).collect())
    }

    fn insert(&self, data: &[u8]) -> Result<u32, String> {
        let hash = xxh3_64(data);
        // HashTable uses the low bits for probing and the high bits
        // for tags. Choose the shard from the middle of the hash.
        let shard = (hash >> 32) as usize % SHARDS;
        let n = self.0[shard].lock().unwrap().insert(hash, data)?;
        Ok(FIRST + n * SHARDS as u32 + shard as u32)
    }

    fn finish(self) -> Table {
        let shards = self
            .0
            .into_iter()
            .map(|entry| {
                let mut shard = entry.into_inner().unwrap();
                shard.table = HashTable::new();
                shard
            })
            .collect();
        Table(shards)
    }
}

struct Table(Vec<Shard>);

impl Table {
    fn slot(temp: u32) -> (usize, usize) {
        let id = (temp - FIRST) as usize;
        (id % SHARDS, id / SHARDS)
    }

    fn record(&self, temp: u32) -> &[u8] {
        let (shard, slot) = Self::slot(temp);
        let shard = &self.0[shard];
        shard.records[slot].data(&shard.bytes)
    }

    fn index(&self, temp: u32) -> u32 {
        let (shard, slot) = Self::slot(temp);
        self.0[shard].records[slot].index
    }

    fn function_type(&self, temp: u32) -> u32 {
        let (shard, slot) = Self::slot(temp);
        let shard = &self.0[shard];
        let record = &shard.records[slot];
        if !matches!(record.kind, LF_FUNC_ID | LF_MFUNC_ID) {
            return NOT_TRANSLATED;
        }
        let ty = read_ul32(&record.data(&shard.bytes)[8..]);
        if ty >= FIRST { self.index(ty) } else { ty }
    }

    fn prefetch(&self, temp: u32) {
        if temp >= FIRST {
            let (shard, slot) = Self::slot(temp);
            mold_common::prefetch(std::ptr::from_ref(&self.0[shard].records[slot]).cast());
        }
    }

    fn assign(&mut self, temp: u32, tpi: &mut Stream, ipi: &mut Stream) -> Result<u32, String> {
        if temp < FIRST {
            return Ok(temp);
        }
        let (shard, slot) = Self::slot(temp);
        let record = &mut self.0[shard].records[slot];
        if record.index == 0 {
            let stream = if records::is_id(record.kind) { ipi } else { tpi };
            record.index = stream.add(temp, record.size())?;
        }
        Ok(record.index)
    }
}

/// Each index, in order, names a record in the table. The secondary
/// hash stream stores a hash for each record and a sparse index mapping
/// some type indices to byte offsets.
#[derive(Default)]
struct Stream {
    records: Vec<u32>,
    size: u32,
    index_offsets: Vec<u8>,
    last_page: u32,
    batches: Vec<u64>,
}

const BATCH_SIZE: usize = 1024;
const HEADER: usize = 56;
const NUM_BUCKETS: u32 = 0x3ffff;

impl Stream {
    fn add(&mut self, temp: u32, len: u32) -> Result<u32, String> {
        let index = FIRST + self.records.len() as u32;
        let end = self.size.checked_add(len).ok_or("type stream exceeds 4 GiB")?;
        if self.records.len().is_multiple_of(BATCH_SIZE) {
            self.batches.push(self.size.into());
        }
        // MSVC indexes the first record starting in each 8 KiB page.
        if self.size == 0 || self.size / 8192 != self.last_page {
            self.last_page = self.size / 8192;
            self.index_offsets.u32(index);
            self.index_offsets.u32(self.size);
        }
        self.size = end;
        self.records.push(temp);
        Ok(index)
    }

    fn write(&self, table: &Table, hash_stream: u16) -> Result<(Vec<u8>, Vec<u8>), String> {
        let size = self.size.checked_add(HEADER as u32).ok_or("type stream is too large")?;
        let hash_bytes = self.records.len() as u32 * 4;
        let hash_size = hash_bytes
            .checked_add(self.index_offsets.len() as u32)
            .ok_or("type hash stream is too large")?;
        if size as usize > isize::MAX as usize || hash_size as usize > isize::MAX as usize {
            return Err("type stream is too large for this host".into());
        }
        let mut data = Vec::with_capacity(size as usize);
        data.u32(20040203); // PdbTpiV80
        data.u32(HEADER as u32);
        data.u32(FIRST);
        data.u32(FIRST + self.records.len() as u32);
        data.u32(self.size);
        data.u16(if self.records.is_empty() { u16::MAX } else { hash_stream });
        data.u16(u16::MAX); // No auxiliary hash stream.
        data.u32(4);
        data.u32(NUM_BUCKETS);
        data.u32(0);
        data.u32(hash_bytes);
        data.u32(hash_bytes);
        data.u32(self.index_offsets.len() as u32);
        data.u32(hash_size);
        data.u32(0); // No hash adjustments.
        debug_assert_eq!(data.len(), HEADER);
        data.resize(size as usize, 0);

        let mut hashes = vec![0; hash_size as usize];
        let (keys, offsets) = hashes.split_at_mut(hash_bytes as usize);
        offsets.copy_from_slice(&self.index_offsets);
        let blocks = split_at_offsets(&mut data[HEADER..], &self.batches);
        self.records
            .par_chunks(BATCH_SIZE)
            .zip(blocks)
            .zip(keys.par_chunks_mut(BATCH_SIZE * 4))
            .try_for_each(|((ids, mut dst), keys)| -> Result<(), String> {
                for (&temp, key) in ids.iter().zip(keys.as_chunks_mut::<4>().0) {
                    let src = table.record(temp);
                    let (record, rest) = dst.split_at_mut(src.len());
                    dst = rest;
                    record.copy_from_slice(src);
                    // Every record passed the same walker before interning.
                    records::remap(record, |n, _| table.index(n)).unwrap();
                    let hash = records::hash(record).ok_or("malformed CodeView type record")?;
                    *key = (hash % NUM_BUCKETS).to_le_bytes();
                }
                Ok(())
            })?;
        Ok((data, hashes))
    }
}

pub(super) fn merge(modules: &[Module<'_>], output: &Path) -> Result<Types, String> {
    let interner = Interner::new();
    let (sources, aliases) = sources::load(modules, output, &interner)?;
    let mut table = interner.finish();
    let mut types = Stream::default();
    let mut ids = Stream::default();
    let mut maps = Vec::with_capacity(sources.len());

    // Assign indices in first appearance order. A PCH precedes its
    // users. Dependencies thus precede uses in the output as well.
    for source in sources {
        let mut indices = source.indices;
        if let Some(order) = source.order {
            for i in order {
                let temp = &mut indices.values[i];
                *temp = table.assign(*temp, &mut types, &mut ids)?;
            }
        } else {
            // The next accesses to the table are effectively random.
            for i in 0..indices.values.len() {
                if let Some(&id) = indices.values.get(i + 16) {
                    table.prefetch(id);
                }
                let temp = &mut indices.values[i];
                *temp = table.assign(*temp, &mut types, &mut ids)?;
            }
        }
        maps.push((Arc::new(indices), source.prefix));
    }

    let ((tpi, tpi_hash), (ipi, ipi_hash)) = {
        let (tpi, ipi) =
            rayon::join(|| types.write(&table, TPI_HASH), || ids.write(&table, IPI_HASH));
        (tpi?, ipi?)
    };
    let functions =
        Arc::new(ids.records.par_iter().map(|&id| table.function_type(id)).collect::<Vec<_>>());
    let maps = aliases
        .into_iter()
        .map(|i| TypeMap {
            indices: maps[i].0.clone(),
            prefix: maps[i].1.map(|j| maps[j].0.clone()),
            functions: functions.clone(),
        })
        .collect();
    Ok(Types { tpi, ipi, tpi_hash, ipi_hash, maps })
}

#[cfg(test)]
mod tests {
    use super::*;
    use records::{LF_ENDPRECOMP, LF_PRECOMP};

    fn module(data: &[u8]) -> Module<'_> {
        Module {
            name: b"source.obj",
            archive: None,
            types: Some(data),
            symbols: Vec::new(),
            contributions: Vec::new(),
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

    #[test]
    fn mixed_type_and_id_streams() {
        let a = types();
        let mut b = 4u32.to_le_bytes().to_vec();
        record(&mut b, 0x1605, &[0, b'x' as u32]); // LF_STRING_ID
        record(&mut b, 0x1201, &[0]);
        record(&mut b, 0x1008, &[0x74, 0, FIRST + 1]);
        record(&mut b, LF_FUNC_ID, &[0, FIRST + 2, b'f' as u32]);
        let merged = merge(&[module(&a), module(&b)], Path::new("test.pdb")).unwrap();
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
    fn precompiled_header_after_user() {
        let mut header = types();
        record(&mut header, LF_ENDPRECOMP, &[123]);
        let mut user = 4u32.to_le_bytes().to_vec();
        record(&mut user, LF_PRECOMP, &[FIRST, 3, 123, 0]);
        record(&mut user, 0x1002, &[FIRST + 1, 0x1000c]); // LF_POINTER
        let pdb = merge(&[module(&user), module(&header)], Path::new("test.pdb")).unwrap();
        assert_eq!(pdb.maps[0].ty(FIRST + 3), FIRST + 2);
        assert_eq!(pdb.maps[0].function_type(FIRST + 2), FIRST + 1);
        assert_eq!(read_ul32(&pdb.tpi[12..]), FIRST + 3);
        assert_eq!(read_ul16(&pdb.tpi[HEADER + 26..]), 0x1002);
    }

    #[test]
    fn forward_reference() {
        let mut obj = 4u32.to_le_bytes().to_vec();
        record(&mut obj, 0x1008, &[0x74, 0, FIRST + 1]);
        record(&mut obj, 0x1201, &[0]);
        let pdb = merge(&[module(&obj)], Path::new("test.pdb")).unwrap();
        assert_eq!(pdb.maps[0].ty(FIRST), FIRST + 1);
        assert_eq!(pdb.maps[0].ty(FIRST + 1), FIRST);
        assert_eq!(&pdb.tpi[HEADER..], &types()[4..28]);
    }

    #[test]
    fn index_offsets() {
        // A 12-byte record straddles the first page boundary.
        let mut obj = 4u32.to_le_bytes().to_vec();
        for i in 0..1500 {
            record(&mut obj, 0x1605, &[0, i]);
        }
        let pdb = merge(&[module(&obj)], Path::new("test.pdb")).unwrap();
        assert_eq!(&pdb.ipi[HEADER..], &obj[4..]);
        let offsets = &pdb.ipi_hash[1500 * 4..];
        assert_eq!(offsets.len(), 3 * 8);
        for (i, &slot) in [0, 683, 1366].iter().enumerate() {
            assert_eq!(read_ul32(&offsets[i * 8..]), FIRST + slot);
            assert_eq!(read_ul32(&offsets[i * 8 + 4..]), slot * 12);
        }
    }

    #[test]
    fn bad_type_records() {
        let mut obj = 4u32.to_le_bytes().to_vec();
        record(&mut obj, 0x1002, &[FIRST, 0x1000c]); // cycle
        assert!(merge(&[module(&obj)], Path::new("test.pdb")).is_err());
        obj.truncate(4);
        record(&mut obj, 0x1201, &[u32::MAX]);
        assert!(merge(&[module(&obj)], Path::new("test.pdb")).is_err());
        obj.truncate(4);
        record(&mut obj, 0x1203, &[0x150d, 0x74]); // LF_MEMBER missing offset and name
        assert!(merge(&[module(&obj)], Path::new("test.pdb")).is_err());
        for n in 5..obj.len() {
            assert!(merge(&[module(&obj[..n])], Path::new("test.pdb")).is_err());
        }
    }
}
