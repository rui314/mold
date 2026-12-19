//! Map original DIE offsets to the offsets of their rewritten copies.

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
