//! This file implements the Identical Code Folding feature which can
//! reduce the output file size of a typical program by a few percent.
//! ICF identifies read-only input sections that happen to be identical
//! and thus can be used interchangeably. ICF leaves one of them and discards
//! the others.
//!
//! ICF is usually used in combination with the -ffunction-sections and
//! -fdata-sections compiler options, so that object files have one section
//! for each function or variable instead of having one large .text or .data.
//! The unit of ICF merging is a section.
//!
//! Two sections are considered identical by ICF if they have the exact
//! same contents, metadata such as section flags, exception handling
//! records, and relocations. The last one is interesting because two
//! relocations are considered identical if they point to the _same_
//! section in terms of ICF.
//!
//! For example, suppose A and B contain the same code except that A
//! calls C and B calls D. We can fold A into B if C and D are identical.
//! If C and D in turn call A and B, we have a cycle. Folding both pairs
//! at once can be valid even if folding either pair alone would not be.
//!
//! Model each candidate section as a vertex, with one edge for each
//! reference to another candidate. Hash the fixed parts of each section
//! first, then repeatedly hash each vertex together with its neighbors'
//! previous digests. This lets us compare the trees obtained by following
//! edges to increasing depths without ever expanding the trees.
//!
//! Each round can split equivalence classes but cannot merge them,
//! assuming no hash collisions. Once the number of classes stops
//! increasing, every pair still in the same class has the same tree
//! to any depth. Each vertex can be processed independently in parallel.

use std::sync::atomic::{AtomicU32, Ordering};

use portable_atomic::AtomicU64;
use rayon::prelude::*;

use crate::fatal;
use crate::perf::{Counter, Timers};
use crate::siphash::SipHash13_128;

/// Format-specific rules for identical code folding. Each candidate
/// section has a dense index in the graph. References to non-candidates
/// contribute their target's identity to the initial digest instead.
pub trait Icf: Sync {
    type Section: Copy + Send + Sync;

    /// Hash the fixed parts of the section and append candidate targets
    /// to edges in the order in which their references were hashed.
    fn compute_digest(
        &self,
        key: &[u8; 16],
        section: Self::Section,
        edges: &mut Vec<u32>,
    ) -> Digest;
    /// The smallest key wins, independently of the order of insertion.
    fn leader_key(&self, section: Self::Section) -> impl Ord;
    fn set_leader(&self, section: Self::Section, leader: Self::Section);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Digest {
    hi: u64,
    lo: u64,
}

impl Digest {
    #[inline]
    fn update(self, hasher: &mut SipHash13_128) {
        hasher.update_u64(self.hi);
        hasher.update_u64(self.lo);
    }

    fn from_ne_bytes(bytes: [u8; 16]) -> Self {
        Self {
            hi: u64::from_ne_bytes(bytes[..8].try_into().unwrap()),
            lo: u64::from_ne_bytes(bytes[8..].try_into().unwrap()),
        }
    }
}

#[inline(always)]
pub fn finish_digest(hasher: SipHash13_128) -> Digest {
    let mut bytes = [0; 16];
    hasher.finish(&mut bytes);
    Digest::from_ne_bytes(bytes)
}

// A concurrent hash map from digest to section. We use it to count the
// number of distinct digests and to elect the leader section of each
// digest's equivalence class.
//
// The number of distinct digests cannot exceed the number of digests,
// so we can allocate a large enough table upfront and never need to
// grow it.
//
// The map is reused across propagation rounds. Instead of clearing the
// table at the start of each round, we stamp each slot with the round
// number in which it was written; a slot stamped with an earlier round
// is treated as vacant.
//
// Each slot consists of two 64-bit words and a vertex index.
// The first word packs the round number, a busy bit, and the upper 48
// bits of digest.hi; the second word holds digest.lo. An inserter
// claims a vacant slot by using compare-and-swap to install the first
// word with the busy bit set, writes the second word and the
// vertex index, and then rewrites the first word with the busy bit
// cleared to publish the slot.
//
// A match compares only the 112 digest bits stored in the two words.
// The low 16 bits of digest.hi determine only where probing starts, and
// linear probing can place a digest past its home slot, so those bits
// are not checked. 112 bits are still plenty under the hash-collision
// assumption that the whole algorithm relies on.
//
// Of all sections inserted with the same digest in the same round, the
// slot ends up pointing to the one with the smallest leader_key, which
// ICF uses as the leader of the digest's equivalence class.
struct DigestMap {
    // Time begins in round 1 so that all-zero slots, the initial state
    // of the table, read as vacant.
    round: u64,
    mask: usize,
    slots: Vec<DigestSlot>,
}

#[derive(Default)]
struct DigestSlot {
    hi: AtomicU64,
    lo: AtomicU64,
    leader: AtomicU32,
}

impl DigestMap {
    fn new(n: usize) -> Self {
        let len = n.saturating_mul(2).next_power_of_two();
        Self { round: 1, mask: len - 1, slots: (0..len).map(|_| DigestSlot::default()).collect() }
    }

    fn next_round(&mut self) {
        self.round += 1;
        if self.round == 1 << 15 {
            // The round number wrapped around, making stale slot stamps
            // ambiguous, so reset the table. In practice, ICF converges long
            // before this point.
            self.slots.par_iter().for_each(|slot| slot.hi.store(0, Ordering::Relaxed));
            self.round = 1;
        }
    }

    // Returns true if the digest was not in the table.
    fn insert<K: Ord>(
        &self,
        digest: Digest,
        candidate: u32,
        leader_key: impl Fn(u32) -> K,
    ) -> bool {
        const BUSY_BIT: u64 = 1 << 48;
        let tag = digest.hi >> 16;
        let value = (self.round << 49) | tag;

        let mut i = digest.hi as usize & self.mask;
        loop {
            let slot = &self.slots[i];
            let mut x = slot.hi.load(Ordering::Acquire);

            // If the slot was last written in an earlier round, it's vacant;
            // try to claim it.
            while x >> 49 != self.round {
                match slot.hi.compare_exchange_weak(
                    x,
                    value | BUSY_BIT,
                    Ordering::Acquire,
                    // On failure the returned value can already be
                    // the published tag. It must acquire the payload.
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        slot.lo.store(digest.lo, Ordering::Relaxed);
                        slot.leader.store(candidate, Ordering::Relaxed);
                        slot.hi.store(value, Ordering::Release);
                        return true;
                    }
                    Err(actual) => x = actual,
                }
            }

            // The slot is occupied. If it holds a different digest, try the
            // next slot.
            if x & 0xffff_ffff_ffff != tag {
                i = (i + 1) & self.mask;
                continue;
            }

            // The tags match; compare the digest bits in the second word,
            // waiting for the writer to publish them if the slot is still
            // being claimed.
            while x & BUSY_BIT != 0 {
                std::hint::spin_loop();
                x = slot.hi.load(Ordering::Acquire);
            }
            if slot.lo.load(Ordering::Relaxed) != digest.lo {
                i = (i + 1) & self.mask;
                continue;
            }

            // The digest is already in the table; keep the slot pointing to
            // the section with the smallest leader key.
            let candidate_key = leader_key(candidate);
            let mut cur = slot.leader.load(Ordering::Relaxed);
            loop {
                if candidate_key >= leader_key(cur) {
                    break;
                }
                match slot.leader.compare_exchange_weak(
                    cur,
                    candidate,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            return false;
        }
    }

    // Returns the section associated with a digest. The digest must have
    // been inserted in the current round, and no insertion may be running
    // concurrently.
    fn find(&self, digest: Digest) -> u32 {
        let value = (self.round << 49) | (digest.hi >> 16);
        let mut i = digest.hi as usize & self.mask;
        loop {
            let slot = &self.slots[i];
            if slot.hi.load(Ordering::Relaxed) == value
                && slot.lo.load(Ordering::Relaxed) == digest.lo
            {
                return slot.leader.load(Ordering::Relaxed);
            }
            i = (i + 1) & self.mask;
        }
    }
}

/// Assign each file a consecutive range of vertex indices. This lets
/// each worker write its sections directly into the final array.
pub fn collect_sections<S: Copy + Send>(
    counts: &[usize],
    init: S,
    fill: impl Fn(usize, u32, &mut [S]) + Sync,
) -> Vec<S> {
    let total = counts
        .iter()
        .try_fold(0u32, |sum, &n| sum.checked_add(u32::try_from(n).ok()?))
        .unwrap_or_else(|| fatal!("too many input sections for ICF")) as usize;

    let mut sections = vec![init; total];
    let mut rest = sections.as_mut_slice();
    let mut chunks = Vec::with_capacity(counts.len());
    for &count in counts {
        let start = total - rest.len();
        let (chunk, tail) = rest.split_at_mut(count);
        chunks.push((start as u32, chunk));
        rest = tail;
    }
    chunks.into_par_iter().enumerate().for_each(|(i, (start, chunk))| fill(i, start, chunk));
    sections
}

// Keep the edges of consecutive candidates together. A block is
// large enough to amortize allocation and small enough to distribute
// the work of hashing the candidates across cores.
const BLOCK_SIZE: usize = 64;

// The candidate edges of one block in CSR form. The edges of its
// ith candidate are values[indices[i]..indices[i + 1]].
struct Edges {
    values: Vec<u32>,
    indices: Vec<u32>,
}

// Gather candidate edges while hashing the relocations so each
// target is looked up just once. The propagation rounds use the
// blocks directly, without copying the edges into a single array.
fn compute_digests<C: Icf>(
    ctx: &C,
    key: &[u8; 16],
    candidates: &[C::Section],
) -> (Vec<Digest>, Vec<Edges>) {
    let mut digests = vec![Digest::default(); candidates.len()];
    let edges = digests
        .par_chunks_mut(BLOCK_SIZE)
        .zip(candidates.par_chunks(BLOCK_SIZE))
        .map(|(block, ids)| {
            let mut values = Vec::new();
            let mut indices = Vec::with_capacity(ids.len() + 1);
            indices.push(0);
            for (digest, &id) in block.iter_mut().zip(ids) {
                *digest = ctx.compute_digest(key, id, &mut values);
                indices.push(
                    u32::try_from(values.len()).unwrap_or_else(|_| fatal!("too many ICF edges")),
                );
            }
            Edges { values, indices }
        })
        .collect();
    (digests, edges)
}

// Hash the current digest of each vertex and those of the vertices
// it refers to. For a vertex without outgoing edges, compute_digest
// already included all of its references.
fn propagate(key: &[u8; 16], cur: &mut Vec<Digest>, next: &mut Vec<Digest>, edges: &[Edges]) {
    next.par_chunks_mut(BLOCK_SIZE).zip(cur.par_chunks(BLOCK_SIZE)).zip(edges).for_each(
        |((out, block), edges)| {
            for (i, digest) in out.iter_mut().enumerate() {
                let begin = edges.indices[i] as usize;
                let end = edges.indices[i + 1] as usize;
                if begin == end {
                    *digest = block[i];
                    continue;
                }
                let mut h = SipHash13_128::new(key);
                block[i].update(&mut h);
                for &j in &edges.values[begin..end] {
                    cur[j as usize].update(&mut h);
                }
                *digest = finish_digest(h);
            }
        },
    );
    std::mem::swap(cur, next);
}

fn count_num_classes<C: Icf>(
    ctx: &C,
    digests: &[Digest],
    sections: &[C::Section],
    map: &mut DigestMap,
) -> usize {
    map.next_round();
    let count = digests
        .par_iter()
        .enumerate()
        .map(|(i, &digest)| {
            usize::from(map.insert(digest, i as u32, |j| ctx.leader_key(sections[j as usize])))
        })
        .sum();
    static COUNTER: Counter = Counter::new("icf_round");
    COUNTER.increment();
    count
}

/// Find the equivalence classes and install the leader of each section.
pub fn find_leaders<C: Icf>(ctx: &C, timers: &Timers, sections: &[C::Section]) {
    if sections.is_empty() {
        return;
    }
    let mut key = [0u8; 16];
    getrandom::fill(&mut key).unwrap_or_else(|err| fatal!("cannot get random bytes: {err}"));

    // `digests` holds the current digest of each vertex.
    let (mut digests, edges) = {
        let _t = timers.start("compute_digests");
        compute_digests(ctx, &key, sections)
    };

    // The digest map is used to count the number of distinct digests in
    // the loop below. As a side effect, it elects a leader for each
    // digest's equivalence class, which the grouping step after the loop
    // uses.
    let mut map = DigestMap::new(digests.len());

    // Digests of vertices with outgoing edges keep changing even after
    // the partition stabilizes. Compare class counts between rounds.
    {
        let _t = timers.start("propagate");
        let mut num_classes = usize::MAX;
        let mut scratch = vec![Digest::default(); digests.len()];
        loop {
            // count_num_classes is as expensive as propagate, so we propagate
            // a few times before counting the number of distinct groups.
            propagate(&key, &mut digests, &mut scratch, &edges);
            propagate(&key, &mut digests, &mut scratch, &edges);
            propagate(&key, &mut digests, &mut scratch, &edges);

            let n = count_num_classes(ctx, &digests, sections, &mut map);
            if n == num_classes {
                break;
            }
            num_classes = n;
        }
    }

    // The last counting round also elected a leader for each digest.
    let _t = timers.start("group");
    sections.par_iter().zip(&digests).for_each(|(&r, &digest)| {
        let leader = sections[map.find(digest) as usize];
        ctx.set_leader(r, leader);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_sections_in_file_order() {
        let counts = [0, 2, 0, 1, 0];
        let sections = collect_sections(&counts, (0, 0), |file, start, out| {
            assert_eq!(out.len(), counts[file]);
            for (i, entry) in out.iter_mut().enumerate() {
                *entry = (file, start + i as u32);
            }
        });
        assert_eq!(sections, [(1, 0), (1, 1), (3, 2)]);
    }

    #[test]
    fn leader_selection_starts_over_each_round() {
        let mut map = DigestMap::new(2);
        let digest = Digest::default();
        let key = |i: u32| [2, 0, 1][i as usize];
        assert!(map.insert(digest, 2, key));
        assert!(!map.insert(digest, 1, key));
        assert!(!map.insert(digest, 0, key));
        assert_eq!(map.find(digest), 1);

        map.next_round();
        assert!(map.insert(digest, 0, key));
        assert!(!map.insert(digest, 2, key));
        assert_eq!(map.find(digest), 2);
    }
}
