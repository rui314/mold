//! Lay out a sequence of aligned members in parallel. The result must
//! be the same as placing the members one at a time. Padding introduced
//! at a group boundary could, for example, add a null function pointer
//! to an array of initializers.

use rayon::prelude::*;

use crate::bits::{align_down, align_to, align_to_mod};

/// The end of a group as a function of its starting offset. Since all
/// alignments are powers of two, shifting the start by the largest
/// alignment shifts the entire group by that much. A smaller shift
/// either fits in the padding or advances the end by one alignment.
pub struct Group {
    size: u64,  // End when starting at zero
    align: u64, // Largest alignment
    slack: u64, // Largest start that still gives the same end
}

impl Default for Group {
    fn default() -> Self {
        Self { size: 0, align: 1, slack: 0 }
    }
}

impl Group {
    /// The member must start at offset `modulus` within an alignment unit.
    #[inline]
    pub fn append(&mut self, size: u64, align: u64, modulus: u64) {
        let start = align_to_mod(self.size, align, modulus);
        // The preceding members' end moves in steps of self.align.
        // Only whole steps fit in the padding before this member.
        self.slack += align_down(start - self.size, self.align);
        self.align = self.align.max(align);
        self.size = start + size;
    }

    pub fn end(&self, start: u64) -> u64 {
        self.size + align_to(start.saturating_sub(self.slack), self.align)
    }
}

pub const GROUP_SIZE: usize = 10000;

/// Summarize groups in parallel, then compute their starting offsets
/// in order. The final offset is the total size.
pub fn group_offsets<T: Sync>(
    members: &[T],
    summarize: impl Fn(&[T]) -> Group + Send + Sync,
) -> (Vec<u64>, u64) {
    let groups: Vec<_> = members.par_chunks(GROUP_SIZE).map(summarize).collect();
    let mut off = 0;
    let starts: Vec<_> = groups
        .iter()
        .map(|g| {
            let start = off;
            off = g.end(start);
            start
        })
        .collect();
    (starts, off)
}

/// Lay out a list of member IDs. The caller records the offsets in
/// the corresponding input sections.
pub fn assign_offsets<T: Sync>(
    members: &[T],
    summarize: impl Fn(&[T]) -> Group + Send + Sync,
    place: impl Fn(&[T], u64) -> u64 + Sync,
) -> u64 {
    if members.len() <= GROUP_SIZE {
        return place(members, 0);
    }
    let (starts, off) = group_offsets(members, summarize);
    members.par_chunks(GROUP_SIZE).zip(starts).for_each(|(m, start)| {
        place(m, start);
    });
    off
}
