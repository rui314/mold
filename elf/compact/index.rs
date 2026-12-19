//! A set of references during scope tracing, and a map from original byte
//! offsets to new offsets or string indices during rewriting.
use std::ops::Range;

// During the scan we only need to ask whether a reference points
// anywhere into a candidate subtree. One bit per input byte suffices.
pub(super) struct Bitmap {
    bits: Vec<u64>,
}

impl Bitmap {
    pub fn new(len: usize) -> Self {
        Self { bits: vec![0; len.div_ceil(64) + 1] }
    }

    pub fn mark(&mut self, x: u32) -> Option<()> {
        *self.bits.get_mut((x / 64) as usize)? |= 1 << (x % 64);
        Some(())
    }

    pub fn any_in(&self, range: Range<u32>) -> bool {
        let start = range.start as usize;
        let end = range.end as usize;
        (start / 64..end.div_ceil(64)).any(|i| {
            let lo = start.saturating_sub(i * 64);
            let hi = (end - i * 64).min(64);
            let mask = (!0u64 << lo) & (!0u64 >> (64 - hi));
            self.bits[i] & mask != 0
        })
    }
}

// Each 64-byte block of input has a bitmap word and a count of the
// set bits in earlier words. Set a bit for each DIE we write and
// append its new offset to values. If the first three DIEs we keep
// start at 12, 40 and 65, first[1] is 2 and values[2] gives the new
// offset of the DIE at 65.
pub(super) struct Index {
    pub bits: Vec<u64>,
    pub first: Vec<u32>,
    pub values: Vec<u32>,
}

impl Index {
    pub fn new(len: usize) -> Self {
        let n = len.div_ceil(64);
        Self { bits: vec![0; n], first: vec![0; n], values: Vec::with_capacity(len / 10) }
    }

    // For strings the workers have already marked the .debug_str
    // offsets in parallel. Number the set bits in offset order so the
    // mapping is independent of which worker marked each string.
    pub fn from_bits(bits: Vec<u64>) -> Option<Self> {
        let mut n = 0usize;
        let first = bits
            .iter()
            .map(|word| {
                let start = n;
                n += word.count_ones() as usize;
                start as u32
            })
            .collect();
        // Shared string indices must fit in four ULEB bytes.
        if n >= 1 << 28 {
            return None;
        }
        Some(Self { bits, first, values: vec![0; n] })
    }

    // Insert offsets in strictly increasing order.
    pub fn push(&mut self, old: usize, new: u32) {
        let i = old / 64;
        if self.bits[i] == 0 {
            self.first[i] = self.values.len() as u32;
        }
        self.bits[i] |= 1 << (old % 64);
        self.values.push(new);
    }

    // first[i] gives the slot of the first set bit in word i. Count the
    // set bits below the requested bit to find its slot in values.
    pub fn id(&self, offset: usize) -> Option<usize> {
        let i = offset / 64;
        let bits = *self.bits.get(i)?;
        let bit = 1u64 << (offset % 64);
        (bits & bit != 0).then(|| (self.first[i] + (bits & (bit - 1)).count_ones()) as usize)
    }

    pub fn get(&self, offset: usize) -> Option<u32> {
        Some(self.values[self.id(offset)?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_on_word_boundary() {
        let mut marked = Bitmap::new(130);
        marked.mark(64).unwrap();
        assert!(!marked.any_in(0..64));
        assert!(marked.any_in(63..65));
        assert!(marked.any_in(64..65));
        assert!(!marked.any_in(65..130));
    }
}
