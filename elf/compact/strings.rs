//! A DW_FORM_strx operand indexes a CU's table of offsets into .debug_str.
//! Many CUs list the same strings, so build one shared .debug_str_offsets
//! table for each offset width. Using the offset as the key also handles
//! references to suffixes without reading or copying the strings.

use super::index::Index;
use super::{Format, contribution};
use crate::arch::Target;
use portable_atomic::{AtomicU64, Ordering};
use rayon::prelude::*;
use std::sync::OnceLock;

// DW_AT_str_offsets_base points to the first slot. Back up to the
// contribution header to find the end of the table.
pub(super) fn entries<E: Target>(data: &[u8], base: usize, fmt: Format) -> Option<&[u8]> {
    let header = fmt.len_size() + 4;
    let table = data.get(base.checked_sub(header)?..)?;
    let (format, size) = contribution::<E>(table, 4)?;
    if fmt != format
        || !size.is_multiple_of(fmt.offset_size())
        || E::read_u16(&table[fmt.len_size()..]) != 5
        || table[header - 2..header] != [0, 0]
    {
        return None;
    }
    Some(&table[header..size])
}

pub(super) struct Shared {
    pub base: usize,
    pub index: Index,
}

// Each set bit marks an offset in .debug_str that needs an index.
// Sampling only determines which strings get the shortest indices.
#[derive(Default)]
pub(super) struct Strings {
    len: usize,
    bits: [OnceLock<Vec<AtomicU64>>; 2],
    pub bases: Vec<(usize, Format)>,
    pub sample: [Vec<usize>; 2],
    pub savings: usize,
}

impl Strings {
    pub fn new(len: usize) -> Self {
        Self { len, ..Self::default() }
    }

    pub fn mark(&self, fmt: Format, offset: usize) -> Option<()> {
        if offset >= self.len {
            return None;
        }
        // Usually only one format is present. Allocate its bitmap on first use.
        let bits = self.bits[fmt as usize].get_or_init(|| {
            let len = match fmt {
                Format::Dwarf32 => self.len.min((u32::MAX as usize).saturating_add(1)),
                Format::Dwarf64 => self.len,
            };
            (0..len.div_ceil(64)).map(|_| AtomicU64::new(0)).collect()
        });
        let word = &bits[offset / 64];
        let bit = 1 << (offset % 64);
        // Many workers mark the same popular strings. Bits only go from
        // zero to one, so a load can often save an atomic write.
        if word.load(Ordering::Relaxed) & bit == 0 {
            word.fetch_or(bit, Ordering::Relaxed);
        }
        Some(())
    }

    /// Writes the shared tables to `offsets` and returns the inverse maps
    /// from .debug_str offsets to indices. Reuses the old tables to map
    /// each CU's original indices to the new ones.
    pub fn build<E: Target>(
        mut self,
        old: &mut [u8],
        prefix: usize,
        offsets: &mut Vec<u8>,
    ) -> Option<[Shared; 2]> {
        // LTO can give several CUs the same table. Split the old tables
        // into disjoint slices so each slot is processed just once.
        self.bases.sort_unstable_by_key(|t| t.0);
        self.bases.dedup();
        let mut tables = Vec::with_capacity(self.bases.len());
        let len = old.len();
        offsets.extend_from_slice(old.get(..prefix)?);
        let mut rest = old;
        for &(base, fmt) in &self.bases {
            let start = base.checked_sub(len - rest.len())?;
            let n = entries::<E>(rest, start, fmt)?.len();
            if n == 0 {
                return None;
            }
            rest.split_off_mut(..start)?;
            tables.push((fmt, rest.split_off_mut(..n)?));
        }
        tables.par_iter().try_for_each(|(fmt, table)| {
            table
                .chunks_exact(fmt.offset_size())
                .try_for_each(|v| self.mark(*fmt, fmt.read::<E>(v, 0)?))
        })?;

        // Emit the narrow table first so its base remains representable.
        let [narrow, wide] = self.bits;
        let [sample32, sample64] = self.sample;
        let shared = [
            encode::<E>(Format::Dwarf32, narrow, sample32, offsets)?,
            encode::<E>(Format::Dwarf64, wide, sample64, offsets)?,
        ];
        // Converting DW_FORM_strp to DW_FORM_strx can grow the table.
        // Skip the conversion if even one-byte indices cannot pay for it.
        if offsets.len() >= len + self.savings {
            return None;
        }
        // Until this point we can still fall back to the original tables.
        // Replace each old slot's string offset with its new index so the
        // DIE writer can translate a local index with a single lookup.
        tables.into_par_iter().for_each(|(fmt, table)| {
            let index = &shared[fmt as usize].index;
            for v in table.chunks_exact_mut(fmt.offset_size()) {
                let id = index.get(fmt.read::<E>(v, 0).unwrap()).unwrap();
                fmt.write::<E>(v, 0, id as usize).unwrap();
            }
        });
        Some(shared)
    }
}

fn encode<E: Target>(
    fmt: Format,
    bits: OnceLock<Vec<AtomicU64>>,
    mut sample: Vec<usize>,
    offsets: &mut Vec<u8>,
) -> Option<Shared> {
    let bits =
        bits.into_inner().unwrap_or_default().into_iter().map(AtomicU64::into_inner).collect();
    let mut index = Index::from_bits(bits)?;
    if index.values.is_empty() {
        return Some(Shared { base: 0, index });
    }
    // Store sample counts in the inverse map until we assign indices.
    // Cap each count so the counting sort needs only 65536 buckets.
    sample.par_sort_unstable();
    for run in sample.chunk_by(|a, b| a == b) {
        let id = index.id(run[0])?;
        index.values[id] = run.len().min(u16::MAX as usize) as u32;
    }

    let start = offsets.len();
    let base = start.checked_add(fmt.len_size() + 4)?;
    if fmt == Format::Dwarf32 && base > u32::MAX as usize {
        return None;
    }
    let end = base.checked_add(index.values.len().checked_mul(fmt.offset_size())?)?;
    offsets.try_reserve_exact(end - start).ok()?;
    offsets.resize(end, 0);
    fmt.set_length::<E>(&mut offsets[start..], end - start)?;
    E::write_u16(&mut offsets[base - 4..], 5); // version followed by two padding bytes
    let entries = &mut offsets[base..];

    // Counting sort in descending frequency order. Ties, including
    // strings missed by sampling, retain their original offset order.
    let mut next = vec![0u32; usize::from(u16::MAX) + 1];
    for &count in &index.values {
        next[count as usize] += 1;
    }
    let mut total = 0;
    for n in next.iter_mut().rev() {
        let count = *n;
        *n = total;
        total += count;
    }

    // Each set bit has one count in values, in the same order. As we
    // write each string offset, replace its count with the slot number.
    let mut values = index.values.iter_mut();
    for (i, mut bits) in index.bits.iter().copied().enumerate() {
        while bits != 0 {
            let offset = i * 64 + bits.trailing_zeros() as usize;
            let value = values.next().unwrap();
            let slot = &mut next[*value as usize];
            fmt.write::<E>(entries, *slot as usize * fmt.offset_size(), offset)?;
            *value = *slot;
            *slot += 1;
            bits &= bits - 1;
        }
    }
    Some(Shared { base, index })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    #[test]
    fn mixed_string_offsets() {
        // Both CUs use .debug_str offset 42. DWARF64 needs a separate
        // table because its slots are twice as wide.
        let narrow = Format::Dwarf32;
        let wide = Format::Dwarf64;
        let mut old = vec![0xff; 4];
        old.extend(20u64.to_le_bytes());
        old.extend(5u32.to_le_bytes());
        old.extend(42u64.to_le_bytes());
        old.extend(42u64.to_le_bytes());
        old.extend(12u32.to_le_bytes());
        old.extend(5u32.to_le_bytes());
        old.extend(42u32.to_le_bytes());
        old.extend(42u32.to_le_bytes());

        let mut strings = Strings::new(43);
        strings.bases = vec![(16, wide), (40, narrow)];
        let mut out = vec![];
        let [a, b] = strings.build::<X86_64>(&mut old, 0, &mut out).unwrap();
        assert_eq!(a.base, 8);
        assert_eq!(b.base, 28);
        assert_eq!(entries::<X86_64>(&out, a.base, narrow).unwrap(), 42u32.to_le_bytes());
        assert_eq!(entries::<X86_64>(&out, b.base, wide).unwrap(), 42u64.to_le_bytes());
        assert_eq!(entries::<X86_64>(&old, 16, wide).unwrap(), [0; 16]);
        assert_eq!(entries::<X86_64>(&old, 40, narrow).unwrap(), [0; 8]);
    }
}
