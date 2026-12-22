//! The global (GSI) and public (PSI) name indices share a stream of
//! CodeView symbol records. The PSI also has an address-to-symbol map.

use std::cmp::Ordering;

use hashbrown::HashSet;
use mold_common::endian::{read_ul16, write_ul16, write_ul32};
use mold_common::output_file::split_at_offsets;
use rayon::prelude::*;

use super::symbols::{GlobalRecord, ModuleData};
use super::{Public, WriteBytes, hash_string_v1};

const S_PUB32: u16 = 0x110e;
const S_UDT: u16 = 0x1108;
const S_CONSTANT: u16 = 0x1107;
const BUCKETS: usize = 4096;

struct Entry<'a> {
    name: &'a [u8],
    offset: u32,
    bucket: u16,
}

impl<'a> Entry<'a> {
    fn new(name: &'a [u8], offset: u32) -> Self {
        let bucket = (hash_string_v1(name) as usize % BUCKETS) as u16;
        Self { name, offset, bucket }
    }

    // A reader may stop searching a bucket early. In particular,
    // shorter names must precede longer ones regardless of spelling.
    fn compare(&self, rhs: &Self) -> Ordering {
        self.bucket
            .cmp(&rhs.bucket)
            .then_with(|| self.name.len().cmp(&rhs.name.len()))
            .then_with(|| {
                self.name
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(rhs.name.iter().map(u8::to_ascii_lowercase))
            })
            .then_with(|| self.offset.cmp(&rhs.offset))
    }
}

fn hash_table(mut entries: Vec<Entry<'_>>) -> Vec<u8> {
    entries.par_sort_unstable_by(Entry::compare);
    let mut bitmap = [0u32; BUCKETS / 32 + 1]; // includes a sentinel bucket
    let mut starts = Vec::new();
    let mut out = Vec::with_capacity(16 + entries.len() * 8 + size_of_val(&bitmap) + BUCKETS * 4);
    out.u32(u32::MAX);
    out.u32(0xeffe_0000 + 19990810);
    out.u32((entries.len() * 8) as u32);
    out.u32(0);

    let mut previous = BUCKETS;
    for (i, entry) in entries.iter().enumerate() {
        let bucket = entry.bucket as usize;
        if bucket != previous {
            // Offsets into the hash record array refer to its layout
            // with an extra 32-bit next pointer per record.
            starts.push(i as u32 * 12);
            bitmap[bucket / 32] |= 1 << (bucket % 32);
            previous = bucket;
        }
        out.u32(entry.offset + 1); // one based
        out.u32(1); // reference count
    }

    let bytes = size_of_val(&bitmap) + starts.len() * 4;
    write_ul32(&mut out[12..], bytes as u32);
    for bits in bitmap {
        out.u32(bits);
    }
    for off in starts {
        out.u32(off);
    }
    out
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
// Assign their offsets now so the name and address indices can proceed
// in parallel with type merging. Allocate the stream only once we know
// the sizes of both the public and global records.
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

pub(super) fn publics(mut syms: Vec<Public<'_>>) -> Result<(Vec<u8>, Publics<'_>), String> {
    syms.par_sort_unstable_by_key(|s| (s.name, s.section, s.offset, s.function));

    // Assign record offsets in lexical order.
    let mut offsets = Vec::with_capacity(syms.len());
    let mut total = 0u32;
    for s in &syms {
        offsets.push(total);
        total = total.checked_add(s.size() as u32).ok_or("public symbol stream exceeds 4 GiB")?;
    }

    let by_name = || {
        let entries = syms
            .par_iter()
            .zip(&offsets)
            .map(|(s, &offset)| Entry::new(s.short_name(), offset))
            .collect();
        hash_table(entries)
    };
    let by_address = || {
        // Record offsets break ties by name for aliases and ICF.
        let mut addresses: Vec<_> = syms
            .par_iter()
            .zip(&offsets)
            .map(|(s, &offset)| (s.section, s.offset, offset))
            .collect();
        addresses.par_sort_unstable();
        addresses
    };
    let (hash, addresses) = rayon::join(by_name, by_address);
    let mut psi = Vec::with_capacity(28 + hash.len() + addresses.len() * 4);
    psi.u32(hash.len() as u32);
    psi.u32((addresses.len() * 4) as u32);
    psi.resize(28, 0); // no incremental link thunks
    psi.extend_from_slice(&hash);
    for (_, _, offset) in addresses {
        psi.u32(offset);
    }
    let batches = offsets.iter().step_by(BATCH).map(|&x| u64::from(x)).collect();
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
) -> Result<(Vec<u8>, Records<'a>), String> {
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
            entries.push(Entry::new(name, size));
            size = size
                .checked_add(record.size(name) as u32)
                .ok_or("PDB symbol stream exceeds 4 GiB")?;
        }
        keep.push(flags);
    }
    drop(seen);

    Ok((hash_table(entries), Records { publics, offsets, keep, size }))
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
        let hash = hash_table(entries);
        assert_eq!(read_ul32(&hash[8..]), 16);
        assert_eq!(read_ul32(&hash[12..]), 520);
        assert_eq!(read_ul32(&hash[16..]), 16);
        assert_eq!(read_ul32(&hash[24..]), 28);
    }

    #[test]
    fn alias_address_order() {
        let syms = vec![
            Public { name: b"c", section: 1, offset: 4, function: true },
            Public { name: b"a", section: 2, offset: 0, function: false },
            Public { name: b"b", section: 1, offset: 4, function: true },
        ];
        let (psi, pubs) = publics(syms).unwrap();
        let (_, records) = globals(&[], pubs).unwrap();
        assert_eq!(records.size(), 48);
        let indices = &psi[28 + read_ul32(&psi) as usize..];
        assert_eq!(
            indices.as_chunks::<4>().0.iter().map(|s| read_ul32(s)).collect::<Vec<_>>(),
            [16, 32, 0]
        );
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
