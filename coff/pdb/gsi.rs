//! The global (GSI) and public (PSI) name indices share a stream of
//! CodeView symbol records. The PSI also has an address-to-symbol map.

use std::cmp::Ordering;

use hashbrown::HashSet;
use mold_common::endian::{read_ul16, write_ul16, write_ul32};
use mold_common::output_file::split_at_offsets;
use rayon::prelude::*;

use super::symbols::{GlobalRecord, ModuleData};
use super::{Public, hash_string_v1};

const S_PUB32: u16 = 0x110e;
const S_UDT: u16 = 0x1108;
const S_CONSTANT: u16 = 0x1107;
const BUCKETS: usize = 4096;

struct Entry<'a> {
    name: &'a [u8],
    offset: u32,
    bucket: u16,
}

fn bucket(name: &[u8]) -> u16 {
    (hash_string_v1(name) as usize % BUCKETS) as u16
}

impl<'a> Entry<'a> {
    fn new(name: &'a [u8], offset: u32) -> Self {
        Self { name, offset, bucket: bucket(name) }
    }

    // A reader may stop searching a bucket early. In particular,
    // shorter names must precede longer ones regardless of spelling.
    fn compare(&self, rhs: &Self) -> Ordering {
        self.bucket.cmp(&rhs.bucket).then_with(|| self.name.len().cmp(&rhs.name.len())).then_with(
            || {
                self.name
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(rhs.name.iter().map(u8::to_ascii_lowercase))
            },
        )
    }
}

// Record offsets in hash order, and the first record of each nonempty
// bucket. The names are no longer needed after sorting.
pub(super) struct Gsi {
    offsets: Vec<u32>,
    buckets: Vec<(u16, u32)>,
}

const BITMAP_SIZE: usize = (BUCKETS / 32 + 1) * 4; // includes a sentinel bucket

impl Gsi {
    fn new(mut entries: Vec<Entry<'_>>) -> Self {
        entries.par_sort_unstable_by(|a, b| a.compare(b).then(a.offset.cmp(&b.offset)));
        Self::from_sorted(entries)
    }

    fn from_sorted(entries: Vec<Entry<'_>>) -> Self {
        let mut offsets = Vec::with_capacity(entries.len());
        let mut buckets = Vec::new();
        let mut previous = None;
        for entry in entries {
            if previous != Some(entry.bucket) {
                buckets.push((entry.bucket, offsets.len() as u32));
                previous = Some(entry.bucket);
            }
            offsets.push(entry.offset);
        }
        Self { offsets, buckets }
    }

    pub(super) fn size(&self) -> usize {
        16 + self.offsets.len() * 8 + BITMAP_SIZE + self.buckets.len() * 4
    }

    /// Write the index into a zero-filled stream.
    pub(super) fn write(self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), self.size());
        let (header, data) = dst.split_at_mut(16);
        let (records, table) = data.split_at_mut(self.offsets.len() * 8);
        write_ul32(header, u32::MAX);
        write_ul32(&mut header[4..], 0xeffe_0000 + 19990810);
        write_ul32(&mut header[8..], records.len() as u32);
        write_ul32(&mut header[12..], table.len() as u32);

        for (offset, record) in self.offsets.into_iter().zip(records.as_chunks_mut::<8>().0) {
            write_ul32(record, offset + 1); // one based
            write_ul32(&mut record[4..], 1); // reference count
        }

        let (bitmap, starts) = table.split_at_mut(BITMAP_SIZE);
        for ((bucket, first), slot) in self.buckets.into_iter().zip(starts.as_chunks_mut::<4>().0) {
            let bucket = bucket as usize;
            bitmap[bucket / 8] |= 1 << (bucket % 8);
            // Offsets into the hash record array refer to its layout
            // with an extra 32-bit next pointer per record.
            write_ul32(slot, first * 12);
        }
    }
}

pub(super) struct Psi {
    hash: Gsi,
    addresses: Vec<u32>,
}

impl Psi {
    pub(super) fn size(&self) -> usize {
        28 + self.hash.size() + self.addresses.len() * 4
    }

    /// Write the index into a zero-filled stream.
    pub(super) fn write(self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), self.size());
        let (header, data) = dst.split_at_mut(28);
        let (hash, addresses) = data.split_at_mut(self.hash.size());
        write_ul32(header, hash.len() as u32);
        write_ul32(&mut header[4..], addresses.len() as u32);
        // No incremental link thunks. Leave the remaining fields zero.
        self.hash.write(hash);
        for (offset, slot) in self.addresses.into_iter().zip(addresses.as_chunks_mut::<4>().0) {
            write_ul32(slot, offset);
        }
    }
}

impl Public<'_> {
    // The largest CodeView record is 0xff00 bytes including the fixed
    // part of S_PUB32 (14 bytes) and the terminating zero.
    fn short_name(&self) -> &[u8] {
        &self.name[..self.name.len().min(0xff00 - 15)]
    }

    fn size(&self) -> usize {
        (15 + self.short_name().len()).next_multiple_of(4)
    }

    fn write(&self, record: &mut [u8]) {
        write_ul16(record, (record.len() - 2) as u16);
        write_ul16(&mut record[2..], S_PUB32);
        write_ul32(&mut record[4..], if self.function { 2 } else { 0 });
        write_ul32(&mut record[8..], self.offset);
        write_ul16(&mut record[12..], self.section);
        let name = self.short_name();
        record[14..14 + name.len()].copy_from_slice(name);
    }
}

// The public records form the prefix of the shared symbol stream.
// Their offsets are known before the global records are collected.
pub(super) struct Publics<'a> {
    symbols: Vec<Public<'a>>,
    batches: Vec<u64>,
    size: u32,
}

const BATCH: usize = 1024;

impl Publics<'_> {
    fn write(self, data: &mut [u8]) {
        let blocks = split_at_offsets(data, &self.batches);
        self.symbols.par_chunks(BATCH).zip(blocks).for_each(|(batch, mut dst)| {
            for sym in batch {
                let (record, rest) = dst.split_at_mut(sym.size());
                sym.write(record);
                dst = rest;
            }
        });
    }
}

pub(super) fn publics(mut syms: Vec<Public<'_>>) -> Result<(Psi, Publics<'_>), String> {
    // Put S_PUB32 records in address order so their stream offsets
    // already form the address map. Only aliases and ICF need a name
    // comparison to break ties. Name lookup uses the separate hash index.
    syms.par_sort_unstable_by_key(|s| (s.section, s.offset, s.name, s.function));

    let mut offsets = Vec::with_capacity(syms.len());
    let mut total = 0u32;
    for s in &syms {
        offsets.push(total);
        total = total.checked_add(s.size() as u32).ok_or("public symbol stream exceeds 4 GiB")?;
    }

    let mut entries: Vec<_> = syms
        .par_iter()
        .zip(&offsets)
        .map(|(s, &offset)| Entry::new(s.short_name(), offset))
        .collect();
    // A case-insensitive lookup can match several distinct symbols.
    // Preserve lexical order among those names regardless of address.
    entries.par_sort_unstable_by(|a, b| {
        a.compare(b).then_with(|| a.name.cmp(b.name)).then(a.offset.cmp(&b.offset))
    });
    let batches = offsets.iter().step_by(BATCH).map(|&x| u64::from(x)).collect();
    let psi = Psi { hash: Gsi::from_sorted(entries), addresses: offsets };
    Ok((psi, Publics { symbols: syms, batches, size: total }))
}

// The shared symbol stream starts with the public records. Offsets for
// the remaining records are relative to the end of that prefix. Keep
// just the layout so the modules can still have their strings fixed up.
pub(super) struct Records<'a> {
    publics: Publics<'a>,
    offsets: Vec<u64>,
    keep: Vec<Vec<bool>>,
    size: u32,
}

pub(super) fn globals<'a>(
    modules: &[ModuleData],
    publics: Publics<'a>,
) -> Result<(Gsi, Records<'a>), String> {
    // Assign offsets in input order. Remember which UDTs and constants
    // survived deduplication so each module can write independently.
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut size = publics.size;
    let mut offsets = Vec::with_capacity(modules.len());
    let mut keep = Vec::with_capacity(modules.len());
    for module in modules {
        offsets.push(u64::from(size - publics.size));
        let mut flags = Vec::with_capacity(module.globals().len());
        for (name, record) in module.globals() {
            if let GlobalRecord::Bytes(data) = record
                && matches!(read_ul16(&data[2..]), S_UDT | S_CONSTANT)
                && !seen.insert(data)
            {
                flags.push(false);
                continue;
            }
            flags.push(true);
            entries.push(Entry { name, offset: size, bucket: 0 });
            size = size
                .checked_add(record.size(name) as u32)
                .ok_or("PDB symbol stream exceeds 4 GiB")?;
        }
        keep.push(flags);
    }
    drop(seen);

    // Long C++ procedure names are scattered across the input files.
    // Hash them in parallel once we know the record offsets.
    entries.par_iter_mut().for_each(|e| e.bucket = bucket(e.name));

    Ok((Gsi::new(entries), Records { publics, offsets, keep, size }))
}

impl Records<'_> {
    pub(super) fn size(&self) -> usize {
        self.size as usize
    }

    /// Write the records into a zero-filled stream in module order.
    pub(super) fn write(self, modules: &[ModuleData], dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), self.size());
        debug_assert_eq!(modules.len(), self.keep.len());
        let (pubs, rest) = dst.split_at_mut(self.publics.size as usize);
        let write_globals = || {
            let blocks = split_at_offsets(rest, &self.offsets);
            modules.par_iter().zip(self.keep).zip(blocks).for_each(|((module, flags), mut dst)| {
                for ((name, record), live) in module.globals().zip(flags) {
                    if live {
                        let (out, tail) = dst.split_at_mut(record.size(name));
                        record.write(name, out);
                        dst = tail;
                    }
                }
                debug_assert!(dst.is_empty());
            });
        };
        rayon::join(|| self.publics.write(pubs), write_globals);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_common::endian::read_ul32;

    #[test]
    fn hash_bucket_order() {
        // Case variants have the same hash. The earlier record wins ties.
        let entries = vec![Entry::new(b"Name", 27), Entry::new(b"name", 15)];
        let plan = Gsi::new(entries);
        let mut hash = vec![0; plan.size()];
        plan.write(&mut hash);
        assert_eq!(read_ul32(&hash[8..]), 16);
        assert_eq!(read_ul32(&hash[12..]), 520);
        assert_eq!(read_ul32(&hash[16..]), 16);
        assert_eq!(read_ul32(&hash[24..]), 28);
    }

    #[test]
    fn sparse_hash_buckets() {
        let plan = Gsi::new(vec![
            Entry { name: b"z", offset: 32, bucket: 4095 },
            Entry { name: b"a", offset: 0, bucket: 0 },
            Entry { name: b"b", offset: 16, bucket: 0 },
        ]);
        let mut hash = vec![0; plan.size()];
        plan.write(&mut hash);
        let (bitmap, starts) = hash[16 + 3 * 8..].split_at(516);
        assert_eq!(bitmap[0], 1);
        assert_eq!(bitmap[511], 0x80);
        assert_eq!(&bitmap[512..], &[0; 4]); // sentinel
        assert_eq!(read_ul32(starts), 0);
        assert_eq!(read_ul32(&starts[4..]), 24);
    }

    #[test]
    fn case_variants_in_address_order() {
        let syms = vec![
            Public { name: b"a", section: 1, offset: 0, function: true },
            Public { name: b"A", section: 1, offset: 4, function: true },
        ];
        let (plan, _) = publics(syms).unwrap();
        assert_eq!(plan.addresses, [0, 16]);
        assert_eq!(plan.hash.offsets, [16, 0]);
    }

    #[test]
    fn alias_address_order() {
        let syms = vec![
            Public { name: b"c", section: 1, offset: 4, function: true },
            Public { name: b"a", section: 2, offset: 0, function: false },
            Public { name: b"b", section: 1, offset: 4, function: true },
        ];
        let (plan, pubs) = publics(syms).unwrap();
        let mut psi = vec![0; plan.size()];
        plan.write(&mut psi);
        let (_, records) = globals(&[], pubs).unwrap();
        assert_eq!(records.size(), 48);
        let indices = &psi[28 + read_ul32(&psi) as usize..];
        assert_eq!(
            indices.as_chunks::<4>().0.iter().map(|s| read_ul32(s)).collect::<Vec<_>>(),
            [0, 16, 32]
        );
        let mut data = vec![0; records.size()];
        records.write(&[], &mut data);
        assert_eq!([data[14], data[30], data[46]], *b"bca");
    }

    #[test]
    fn public_symbol_batches() {
        let long = vec![b'z'; 65536];
        let mut syms: Vec<_> = (0..1024)
            .rev()
            .map(|offset| Public { name: b"test", section: 1, offset, function: true })
            .collect();
        syms.push(Public { name: &long, section: 2, offset: 3, function: false });
        let (_, pubs) = publics(syms).unwrap();
        let (_, plan) = globals(&[], pubs).unwrap();
        let mut records = vec![0; plan.size()];
        plan.write(&[], &mut records);
        let (first, last) = records.split_at(20 * 1024);
        for (i, record) in first.as_chunks::<20>().0.iter().enumerate() {
            assert_eq!(read_ul32(&record[8..]), i as u32);
            assert_eq!(&record[14..], b"test\0\0");
        }
        assert_eq!(last.len(), 0xff00);
        assert_eq!(read_ul16(last), 0xfefe);
        assert_eq!(last[0xfeff], 0);
    }
}
