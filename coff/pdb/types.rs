//! Merge the CodeView types from all input files. CodeView uses local
//! indices for references between records. The same pointer type in two
//! files need not have the same bytes, as the pointee's index may differ.
//!
//! 1. Intern each file's types in dependency order, in parallel across
//!    files. Replace each reference by the pointee's ID in a shared
//!    table. Once references have been replaced, equal types have equal
//!    bytes, so even a hash collision cannot conflate distinct types.
//! 2. Find the first file that mentions each type. Collect the types
//!    owned by each file in dependency order and concatenate the lists
//!    in file order. A type's position in its stream gives its final
//!    index, regardless of which thread inserted it.
//! 3. Copy the unique records and replace the temporary IDs with final
//!    indices in parallel. The PDB numbers types (TPI) and items such as
//!    function IDs and source locations (IPI) separately.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use hashbrown::{HashTable, hash_table::Entry};
use mold_common::endian::{read_ul16, read_ul32};
use mold_common::output_file::split_at_offsets;
use mold_common::perf::Timer;
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use super::{IPI, IPI_HASH, Module, TPI, TPI_HASH, WriteBytes};
use records::{LF_FUNC_ID, LF_MFUNC_ID, Space};
use sources::Source;

mod records;
mod sources;

pub(super) use records::numeric_size;

/// Smaller indices encode primitive types directly.
const FIRST: u32 = 0x1000;
const NOT_TRANSLATED: u32 = 7;

pub(super) struct Types {
    table: Table,
    tpi: Stream,
    ipi: Stream,
}

impl Types {
    pub fn set_sizes(&self, lengths: &mut [usize]) -> Result<(), String> {
        (lengths[TPI], lengths[TPI_HASH as usize]) = self.tpi.sizes()?;
        (lengths[IPI], lengths[IPI_HASH as usize]) = self.ipi.sizes()?;
        Ok(())
    }

    pub fn write(self, streams: &mut [&mut [u8]]) -> Result<(), String> {
        let [tpi, ipi, tpi_hash, ipi_hash] =
            streams.get_disjoint_mut([TPI, IPI, TPI_HASH as usize, IPI_HASH as usize]).unwrap();
        let (a, b) = rayon::join(
            || self.tpi.write(&self.table, TPI_HASH, tpi, tpi_hash),
            || self.ipi.write(&self.table, IPI_HASH, ipi, ipi_hash),
        );
        a.and(b)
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
    // First the earliest source containing the record, then the final
    // TPI or IPI index. Each parallel pass finishes before the next one.
    index: AtomicU32,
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
                    index: AtomicU32::new(u32::MAX),
                });
                self.bytes.extend_from_slice(bytes);
                entry.insert(n as u32);
                Ok(n as u32)
            }
        }
    }
}

// Each insertion holds one lock, even when the record refers to types
// in other shards. Keep independently updated locks off the same line.
#[derive(Default)]
#[repr(align(128))]
struct LockedShard(Mutex<Shard>);

struct Interner {
    shards: Vec<LockedShard>,
}

impl Interner {
    fn new() -> Self {
        Self { shards: (0..SHARDS).map(|_| LockedShard::default()).collect() }
    }

    fn insert(&self, data: &[u8]) -> Result<u32, String> {
        let hash = xxh3_64(data);
        // HashTable uses the low bits for probing and the high bits
        // for tags. Choose the shard from the middle of the hash.
        let shard = (hash >> 32) as usize % SHARDS;
        let n = self.shards[shard].0.lock().unwrap().insert(hash, data)?;
        // Both passes use the same record walker. Leave [0, FIRST)
        // available for primitive types, and pack (slot, shard) in the
        // remaining indices so references still fit in four bytes.
        Ok(FIRST + n * SHARDS as u32 + shard as u32)
    }

    fn finish(self) -> Table {
        // Once references are IDs, all subsequent accesses are by slot.
        // Release the hash tables before allocating the output streams.
        let shards = self
            .shards
            .into_iter()
            .map(|LockedShard(entry)| {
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

    fn data(&self, temp: u32) -> &[u8] {
        let (shard, slot) = Self::slot(temp);
        let shard = &self.0[shard];
        shard.records[slot].data(&shard.bytes)
    }

    fn record(&self, temp: u32) -> &Record {
        let (shard, slot) = Self::slot(temp);
        &self.0[shard].records[slot]
    }

    fn index(&self, temp: u32) -> u32 {
        self.record(temp).index.load(Relaxed)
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
}

fn assign_indices(sources: &[Source], table: &Table) -> Result<(Stream, Stream), String> {
    // Only successfully loaded sources participate. A compiler PDB
    // can fail after interning some of its types. A PCH always comes
    // before its users in this list.
    sources.par_iter().enumerate().for_each(|(i, source)| {
        for id in source.records() {
            let owner = &table.record(id).index;
            if owner.load(Relaxed) > i as u32 {
                owner.fetch_min(i as u32, Relaxed);
            }
        }
    });

    // Only the owner can select a record. Walk each source in order
    // and clear the owner on the first occurrence so duplicates within
    // the same source are skipped too.
    let (types, ids): (Vec<_>, Vec<_>) = sources
        .par_iter()
        .enumerate()
        .flat_map_iter(|(i, source)| {
            source.records().filter(move |&id| {
                let owner = &table.record(id).index;
                if owner.load(Relaxed) != i as u32 {
                    return false;
                }
                owner.store(u32::MAX, Relaxed);
                true
            })
        })
        .partition(|&id| !records::is_id(table.record(id).kind));

    let (types, ids) = rayon::join(|| Stream::new(table, types), || Stream::new(table, ids));
    Ok((types?, ids?))
}

/// Each index, in order, names a record in the table. The secondary
/// hash stream stores a hash for each record and a sparse index mapping
/// some type indices to byte offsets.
#[derive(Default)]
struct Stream {
    // Temporary record IDs in final PDB order.
    records: Vec<u32>,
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
    fn new(table: &Table, records: Vec<u32>) -> Result<Self, String> {
        // Do the random accesses to the type table in parallel. Only
        // the prefix sum over the packed array of lengths is serial.
        let sizes: Vec<_> = records
            .par_iter()
            .enumerate()
            .map(|(i, &id)| {
                let record = table.record(id);
                record.index.store(FIRST + i as u32, Relaxed);
                record.size()
            })
            .collect();
        let mut stream = Stream { records, ..Default::default() };
        let mut last_page = u32::MAX;
        for (i, len) in sizes.into_iter().enumerate() {
            if i.is_multiple_of(BATCH_SIZE) {
                stream.batches.push(stream.size.into());
            }
            // MSVC indexes the first record starting in each 8 KiB page.
            if stream.size / 8192 != last_page {
                last_page = stream.size / 8192;
                stream.index_offsets.u32(FIRST + i as u32);
                stream.index_offsets.u32(stream.size);
            }
            stream.size = stream.size.checked_add(len).ok_or("type stream exceeds 4 GiB")?;
        }
        Ok(stream)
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
        table: &Table,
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
        self.records
            .par_chunks(BATCH_SIZE)
            .zip(blocks)
            .zip(keys.par_chunks_mut(BATCH_SIZE * 4))
            .try_for_each(|((ids, mut dst), keys)| -> Result<(), String> {
                for (&temp, key) in ids.iter().zip(keys.as_chunks_mut::<4>().0) {
                    let src = table.data(temp);
                    let (record, rest) = dst.split_at_mut(src.len());
                    dst = rest;
                    record.copy_from_slice(src);
                    // Every record passed the same walker before interning.
                    records::remap(record, |n, _| table.index(n)).unwrap();
                    let hash = records::hash(record).ok_or("malformed CodeView type record")?;
                    *key = (hash % NUM_BUCKETS).to_le_bytes();
                }
                Ok(())
            })
    }
}

pub(super) fn merge(
    modules: &[Module<'_>],
    output: &Path,
    timer: &Timer,
) -> Result<(Types, Vec<TypeMap>), String> {
    let t = timer.child("intern_types");
    let interner = Interner::new();
    let (sources, module_sources) = sources::load(modules, output, &interner)?;
    let table = interner.finish();
    drop(t);

    let t = timer.child("assign_type_indices");
    let (types, ids) = assign_indices(&sources, &table)?;
    drop(t);

    // The symbol merger needs final indices now. Keep the original
    // records for the stream writers until the output is mapped.
    let _t = timer.child("resolve_type_maps");
    let (source_maps, functions) = rayon::join(
        || sources.into_par_iter().map(|s| s.finish(&table)).collect::<Vec<_>>(),
        || ids.records.par_iter().map(|&id| table.function_type(id)).collect::<Vec<_>>(),
    );
    let functions = Arc::new(functions);
    // Symbol records use local indices. Give each module its source's
    // translation table, including the shared PCH prefix if present.
    let maps = module_sources
        .into_iter()
        .map(|i| {
            let (indices, prefix) = &source_maps[i];
            TypeMap {
                indices: indices.clone(),
                prefix: prefix.map(|j| source_maps[j].0.clone()),
                functions: functions.clone(),
            }
        })
        .collect();
    Ok((Types { table, tpi: types, ipi: ids }, maps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use records::{LF_ENDPRECOMP, LF_PRECOMP};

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
            symbols: vec![],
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
        let merged = merge(&[module(&a), module(&b)]).unwrap();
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
    fn index_offsets() {
        // A 12-byte record straddles the first page boundary.
        let mut obj = 4u32.to_le_bytes().to_vec();
        for i in 0..1500 {
            record(&mut obj, 0x1605, &[0, i]);
        }
        let pdb = merge(&[module(&obj)]).unwrap();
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
