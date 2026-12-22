//! Merge the CodeView types from all input files. CodeView uses local
//! indices for references between records. The same pointer type in two
//! files need not have the same bytes, as the pointee's index may differ.
//!
//! Each file is a DAG, even when the source language has recursive types.
//! A forward declaration is its own CodeView record. Compute digests in
//! dependency order, then group them in parallel as in ICF. Pick the
//! earliest occurrence in input order, with PCH producers before their
//! users and dependencies before their users within each file. A type
//! picked this way can only refer to a type that was picked earlier.
//! As in ICF, we assume that identical 128-bit digests identify equal
//! records. Neither the hash key nor insertion order affects numbering.

use std::path::Path;
use std::sync::Arc;

use mold_common::endian::{read_ul16, read_ul32, write_ul16};
use mold_common::icf;
use mold_common::output_file::split_at_offsets;
use mold_common::perf::Timer;
use rayon::prelude::*;

use super::{IPI, IPI_HASH, Module, TPI, TPI_HASH, WriteBytes};
use records::{LF_FUNC_ID, LF_MFUNC_ID, Space};
use sources::Source;

mod records;
mod sources;

pub(super) use records::numeric_size;

/// Smaller indices encode primitive types directly.
const FIRST: u32 = 0x1000;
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

#[derive(Clone, Copy)]
struct Record {
    file: u16,
    from_ipi: bool,
    offset: u32,
}

struct Table<'a> {
    inputs: Vec<sources::Input<'a>>,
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
        self.maps[r.file as usize].ty(read_ul32(&record[8..]))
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
    let pages: Vec<_> = sources.iter().flat_map(|s| s.digests.chunks(PAGE)).collect();
    let groups = icf::DigestMap::new(count);
    let digest_at = |i: u32| pages[i as usize / PAGE][i as usize % PAGE];
    let slots: Vec<Vec<u32>> = sources
        .par_iter()
        .map(|s| {
            s.digests
                .iter()
                .enumerate()
                .map(|(j, &digest)| {
                    let id = s.start + j as u32;
                    groups.insert(digest, id, digest_at, |i| i).0 as u32
                })
                .collect()
        })
        .collect();
    let groups = groups.finish();
    drop(pages);
    drop(t);

    // Both streams use consecutive indices starting at FIRST. Keep the
    // winners in input order in each stream, regardless of insertion order.
    let t = timer.child("assign_type_indices");
    let (types, ids): (Vec<_>, Vec<_>) = sources
        .par_iter_mut()
        .zip(&slots)
        .enumerate()
        .flat_map_iter(|(i, (s, slots))| {
            s.digests = vec![];
            let groups = &groups;
            slots.iter().enumerate().filter_map(move |(j, &slot)| {
                if groups.get(slot as usize) != s.start + j as u32 {
                    return None;
                }
                let record = s.record(i, j);
                let is_id = records::is_id(read_ul16(&s.input.data(record)[2..]));
                Some((record, slot, is_id))
            })
        })
        .partition_map(|(record, slot, is_id)| {
            use rayon::iter::Either::{Left, Right};
            if is_id { Right((record, slot)) } else { Left((record, slot)) }
        });

    // Each group now has exactly one owner. Reuse the hash table
    // slots to map the local indices to final TPI and IPI indices.
    let assign = |winners: Vec<(Record, u32)>| {
        winners
            .into_par_iter()
            .enumerate()
            .map(|(i, (r, slot))| {
                groups.set(slot as usize, FIRST + i as u32);
                r
            })
            .collect::<Vec<_>>()
    };
    let pair = rayon::join(|| assign(types), || assign(ids));
    drop(t);

    let _t = timer.child("resolve_type_maps");
    sources.par_iter_mut().zip(slots).for_each(|(s, slots)| {
        for id in &mut s.indices.slots {
            if *id >= FIRST {
                let slot = slots[(*id - FIRST) as usize];
                *id = groups.get(slot as usize);
            }
        }
    });
    drop(groups);
    Ok(pair)
}

/// Each index, in order, names a record in the table. The secondary
/// hash stream stores a hash for each record and a sparse index mapping
/// some type indices to byte offsets.
#[derive(Default)]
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
    fn new(table: &Table<'_>, records: Vec<Record>) -> Result<Self, String> {
        let sizes: Vec<_> =
            records.par_iter().map(|&id| table.data(id).len().next_multiple_of(4) as u32).collect();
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
        self.records
            .par_chunks(BATCH_SIZE)
            .zip(blocks)
            .zip(keys.par_chunks_mut(BATCH_SIZE * 4))
            .try_for_each(|((ids, mut dst), keys)| -> Result<(), String> {
                for (&id, key) in ids.iter().zip(keys.as_chunks_mut::<4>().0) {
                    let src = table.data(id);
                    let len = src.len().next_multiple_of(4);
                    let (record, rest) = dst.split_at_mut(len);
                    dst = rest;
                    copy_record(record, src);
                    let map = &table.maps[id.file as usize];
                    // We already walked every field while hashing the record.
                    records::remap(record, |n, space| map.lookup(n, space))
                        .expect("validated CodeView record");
                    let hash = records::hash(record).ok_or("malformed CodeView type record")?;
                    *key = (hash % NUM_BUCKETS).to_le_bytes();
                }
                Ok(())
            })
    }
}

pub(super) fn merge<'a>(
    modules: &[Module<'a>],
    output: &Path,
    timer: &Timer,
) -> Result<(Types<'a>, Vec<TypeMap>), String> {
    let t = timer.child("hash_types");
    let (mut sources, module_sources) = sources::load(modules, output, &icf::new_key())?;
    drop(t);
    let (types, ids) = group(&mut sources, timer)?;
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
    let (tpi, (ipi, functions)) = rayon::join(
        || Stream::new(&table, types),
        || {
            let functions =
                Arc::new(ids.par_iter().map(|&r| table.function_type(r)).collect::<Vec<_>>());
            (Stream::new(&table, ids), functions)
        },
    );
    let maps = module_sources
        .into_iter()
        .map(|i| TypeMap { functions: functions.clone(), ..table.maps[i].clone() })
        .collect();
    Ok((Types { table, tpi: tpi?, ipi: ipi? }, maps))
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
