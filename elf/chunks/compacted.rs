//! Relocated debug sections after DWARF compaction.

use std::ops::Range;

use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::ChunkHeader;

/// An output chunk holding the DWARF rewritten by `--compact-debug`.
/// It replaces the original output section once compaction succeeds.
/// The bytes are already relocated. With `--compress-debug-sections`
/// they become the compressor's input. Otherwise we write them directly
/// to the output file.
pub struct CompactedSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    pub contents: Vec<u8>,
    // Each worker reserves space for a compilation unit before it knows
    // the final size. These ranges select the used bytes in output order
    // so we can skip the gaps without an extra copy. An empty list means
    // the entire buffer.
    pub ranges: Vec<Range<usize>>,
}

impl<E: Target> CompactedSection<E> {
    pub fn write_to(&self, mut buf: &mut [u8]) {
        if self.ranges.is_empty() {
            const BLOCK: usize = 2 * 1024 * 1024;
            buf.par_chunks_mut(BLOCK)
                .zip(self.contents.par_chunks(BLOCK))
                .for_each(|(dst, src)| dst.copy_from_slice(src));
            return;
        }

        // Split the destination into disjoint slices for parallel copying.
        let parts: Vec<_> = self
            .ranges
            .iter()
            .map(|r| {
                let dst = buf.split_off_mut(..r.len()).unwrap();
                (dst, &self.contents[r.clone()])
            })
            .collect();
        debug_assert!(buf.is_empty());
        parts.into_par_iter().for_each(|(dst, src)| dst.copy_from_slice(src));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;
    use crate::elf::SHT_PROGBITS;

    #[test]
    fn copies_selected_ranges_in_order() {
        let section = CompactedSection {
            hdr: ChunkHeader::<X86_64>::new(".debug_info", SHT_PROGBITS, 0),
            contents: b"U1a...U2b...base".to_vec(),
            ranges: vec![0..2, 12..16, 2..3, 6..8, 12..16, 8..9],
        };
        let mut buf = [0; 14];
        section.write_to(&mut buf);
        assert_eq!(&buf, b"U1baseaU2baseb");
    }
}
