//! The global (GSI) and public (PSI) name indices share a stream of
//! CodeView symbol records. The PSI also has an address-to-symbol map.

use std::cmp::Ordering;

use hashbrown::HashSet;
use mold_common::endian::{read_ul16, write_ul32};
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
    fn new(name: &'a [u8], offset: usize) -> Self {
        let bucket = (hash_string_v1(name) as usize % BUCKETS) as u16;
        Self { name, offset: offset as u32, bucket }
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

pub(super) fn publics(mut syms: Vec<Public<'_>>) -> Result<(Vec<u8>, Vec<u8>), String> {
    syms.par_sort_unstable_by_key(|s| (s.name, s.section, s.offset, s.function));

    let mut records = Vec::new();
    let mut entries = Vec::with_capacity(syms.len());
    let mut addresses = Vec::with_capacity(syms.len());
    for s in syms {
        // A CodeView symbol is at most 0xff00 bytes. The fixed part of
        // S_PUB32 is 14 bytes and the name has a terminating zero.
        let name = &s.name[..s.name.len().min(0xff00 - 15)];
        let len = (15 + name.len()).next_multiple_of(4);
        entries.push(Entry::new(name, records.len()));
        addresses.push((s.section, s.offset, records.len() as u32));
        records.u16((len - 2) as u16);
        records.u16(S_PUB32);
        records.u32(if s.function { 2 } else { 0 });
        records.u32(s.offset);
        records.u16(s.section);
        records.cstring(name);
        records.align4();
    }
    if records.len() >= u32::MAX as usize {
        return Err("public symbol stream exceeds 4 GiB".into());
    }

    // The last key in the address sort is the offset in the name-sorted
    // records. This orders aliases by name even when ICF folded them.
    let (hash, ()) = rayon::join(|| hash_table(entries), || addresses.par_sort_unstable());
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
            entries.push(Entry::new(name, records.len()));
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
}
