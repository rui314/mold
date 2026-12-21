//! The global (GSI) and public (PSI) name indices share a stream of
//! CodeView symbol records. The PSI also has an address-to-symbol map.

use std::cmp::Ordering;

use hashbrown::HashSet;
use mold_common::endian::{read_ul16, write_ul16, write_ul32};
use mold_common::output_file::split_at_offsets;
use rayon::prelude::*;

use super::symbols::ModuleData;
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

pub(super) fn publics(mut syms: Vec<Public<'_>>) -> Result<(Vec<u8>, Vec<u8>), String> {
    syms.par_sort_unstable_by_key(|s| (s.name, s.section, s.offset, s.function));

    // Assign record offsets in lexical order. The public index, the
    // address map and the serialized records can then proceed independently.
    let mut offsets = Vec::with_capacity(syms.len());
    let mut total = 0u32;
    for s in &syms {
        offsets.push(total);
        total = total.checked_add(s.size() as u32).ok_or("public symbol stream exceeds 4 GiB")?;
    }

    let serialize = || {
        const BATCH: usize = 1024;
        let batches: Vec<_> = offsets.iter().step_by(BATCH).map(|&x| u64::from(x)).collect();
        let mut data = vec![0; total as usize];
        let blocks = split_at_offsets(&mut data, &batches);
        syms.par_chunks(BATCH).zip(blocks).for_each(|(batch, mut dst)| {
            for sym in batch {
                let (record, rest) = dst.split_at_mut(sym.size());
                sym.write(record);
                dst = rest;
            }
        });
        data
    };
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
    let (hash, (addresses, records)) = rayon::join(by_name, || rayon::join(by_address, serialize));
    let mut psi = Vec::with_capacity(28 + hash.len() + addresses.len() * 4);
    psi.u32(hash.len() as u32);
    psi.u32((addresses.len() * 4) as u32);
    psi.resize(28, 0); // no incremental link thunks
    psi.extend_from_slice(&hash);
    for (_, _, offset) in addresses {
        psi.u32(offset);
    }
    Ok((psi, records))
}

pub(super) fn globals(modules: &[ModuleData], records: &mut Vec<u8>) -> Result<Vec<u8>, String> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for module in modules {
        for (name, record) in module.globals() {
            let kind = read_ul16(&record[2..]);
            if matches!(kind, S_UDT | S_CONSTANT) && !seen.insert(record) {
                continue;
            }
            entries.push(Entry::new(name, records.len() as u32));
            records.extend_from_slice(record);
        }
    }
    if records.len() >= u32::MAX as usize {
        return Err("PDB symbol stream exceeds 4 GiB".into());
    }
    Ok(hash_table(entries))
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
        let (psi, records) = publics(syms).unwrap();
        assert_eq!(records.len(), 48);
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
        let (_, records) = publics(syms).unwrap();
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
