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

use std::sync::atomic::Ordering::Relaxed;

use portable_atomic::AtomicU64;
use rayon::iter::repeat_n;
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

    /// CodeView global hashes have only 64 bits. Use the high bits
    /// for the slot number and the low bits for the tag.
    pub fn from_u64(hash: u64) -> Self {
        Self { hi: hash << 48, lo: hash }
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

/// A concurrent map from digest to the candidate with the smallest key.
/// ICF reuses it across rounds. The PDB type graph is acyclic, so the
/// linker can compute its digests in dependency order in a single round.
///
/// Each slot packs a 16-bit round, a 16-bit hash tag and a 32-bit leader
/// index. A slot from an earlier round counts as empty. The tag avoids
/// fetching the full digest on most probe misses.
///
/// Each candidate's digest and key are immutable throughout a round.
/// Once occupied, a slot can only change to a better leader with the
/// same digest. The slot fits in one atomic word and there is no other
/// data to publish, so relaxed loads and compare-and-swaps suffice.
pub struct DigestMap {
    round: u64,
    slots: Vec<AtomicU64>,
}

impl DigestMap {
    /// Allocate space for n distinct digests at a load factor of 2/3.
    pub fn new(n: usize) -> Self {
        let len = n.saturating_add(n.div_ceil(2)).max(1);
        let mut slots = Vec::<AtomicU64>::with_capacity(len);
        crate::mem::madvise_hugepage_for_vec(&slots);
        (0..len).into_par_iter().map(|_| AtomicU64::new(0)).collect_into_vec(&mut slots);
        Self { round: 1, slots }
    }

    fn next_round(&mut self) {
        self.round += 1;
        if self.round == 1 << 16 {
            // A wrapped stamp could make an old entry appear current.
            self.slots.par_iter().for_each(|slot| slot.store(0, Relaxed));
            self.round = 1;
        }
    }

    fn tag(&self, digest: Digest) -> u64 {
        (self.round << 16) | (digest.hi >> 48)
    }

    // Find the matching slot or the first vacant slot.
    fn probe(&self, digest: Digest, digest_at: impl Fn(u32) -> Digest) -> Option<(usize, u64)> {
        let tag = self.tag(digest);
        // Map a uniform 64-bit hash into an arbitrary number of slots
        // without rounding the table size up to a power of two.
        let len = self.slots.len();
        let mut i = ((u128::from(digest.lo) * len as u128) >> 64) as usize;
        let start = i;
        loop {
            let x = self.slots[i].load(Relaxed);
            if x >> 48 != self.round || (x >> 32 == tag && digest_at(x as u32) == digest) {
                return Some((i, x));
            }
            i += 1;
            if i == len {
                i = 0;
            }
            if i == start {
                return None;
            }
        }
    }

    /// Return a stable slot number and whether the digest was new.
    /// All insertions in one round must agree on the digest and key
    /// of each candidate. The minimum key wins, independent of order.
    /// Return None if the table is full.
    pub fn try_insert<K: Ord>(
        &self,
        digest: Digest,
        candidate: u32,
        digest_at: impl Fn(u32) -> Digest,
        leader_key: impl Fn(u32) -> K,
    ) -> Option<(usize, bool)> {
        let value = (self.tag(digest) << 32) | u64::from(candidate);
        loop {
            let (i, x) = self.probe(digest, &digest_at)?;
            let vacant = x >> 48 != self.round;
            if !vacant && leader_key(x as u32) <= leader_key(candidate) {
                return Some((i, false));
            }
            if self.slots[i].compare_exchange_weak(x, value, Relaxed, Relaxed).is_ok() {
                return Some((i, vacant));
            }
        }
    }

    /// As try_insert, for callers such as ICF that allocate enough
    /// space for every candidate to have a distinct digest.
    pub fn insert<K: Ord>(
        &self,
        digest: Digest,
        candidate: u32,
        digest_at: impl Fn(u32) -> Digest,
        leader_key: impl Fn(u32) -> K,
    ) -> (usize, bool) {
        self.try_insert(digest, candidate, digest_at, leader_key).unwrap()
    }

    /// Finish grouping. The returned array can be reused to replace
    /// each group's leader with its final output index.
    pub fn finish(self) -> Groups {
        Groups(self.slots)
    }

    // ICF looks up each digest again to avoid saving slots in every round.
    fn find(&self, digest: Digest, digest_at: impl Fn(u32) -> Digest) -> u32 {
        let (_, x) = self.probe(digest, digest_at).unwrap();
        debug_assert_eq!(x >> 48, self.round);
        x as u32
    }
}

/// A value for each group, initially its leader. The caller indexes
/// these values by slot numbers returned by DigestMap::try_insert.
pub struct Groups(Vec<AtomicU64>);

impl Groups {
    pub fn get(&self, slot: usize) -> u32 {
        self.0[slot].load(Relaxed) as u32
    }

    pub fn set(&self, slot: usize, id: u32) {
        self.0[slot].store(u64::from(id), Relaxed);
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

    let mut sections: Vec<_> = repeat_n(init, total).collect();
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
    indices: [u32; BLOCK_SIZE + 1],
}

impl Edges {
    fn targets(&self, i: usize) -> &[u32] {
        &self.values[self.indices[i] as usize..self.indices[i + 1] as usize]
    }
}

// Gather candidate edges while hashing the relocations so each
// target is looked up just once. The propagation rounds use the
// blocks directly, without copying the edges into a single array.
fn compute_digests<C: Icf>(
    ctx: &C,
    key: &[u8; 16],
    candidates: &[C::Section],
) -> (Vec<Digest>, Vec<Edges>) {
    let mut digests: Vec<_> = repeat_n(Digest::default(), candidates.len()).collect();
    let edges = digests
        .par_chunks_mut(BLOCK_SIZE)
        .zip(candidates.par_chunks(BLOCK_SIZE))
        .map(|(block, ids)| {
            let mut values = Vec::new();
            let mut indices = [0; BLOCK_SIZE + 1];
            for ((digest, &id), end) in block.iter_mut().zip(ids).zip(&mut indices[1..]) {
                *digest = ctx.compute_digest(key, id, &mut values);
                *end = u32::try_from(values.len()).unwrap_or_else(|_| fatal!("too many ICF edges"));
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
        |((out, block), local)| {
            for (i, digest) in out.iter_mut().enumerate() {
                let targets = local.targets(i);
                if targets.is_empty() {
                    *digest = block[i];
                    continue;
                }
                let mut h = SipHash13_128::new(key);
                block[i].update(&mut h);
                // Distinguish a chain from several direct references.
                h.update_u64(targets.len() as u64);
                for &j in targets {
                    cur[j as usize].update(&mut h);
                }

                // Propagate differences up to eight steps per round along
                // chains of functions that each call the next. Stop at a
                // branch or a leaf. The bound also handles cycles.
                if let &[first] = targets {
                    let mut j = first as usize;
                    for _ in 1..8 {
                        let &[target] = edges[j / BLOCK_SIZE].targets(j % BLOCK_SIZE) else {
                            break;
                        };
                        j = target as usize;
                        cur[j].update(&mut h);
                    }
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
            let (_, new) = map.insert(
                digest,
                i as u32,
                |j| digests[j as usize],
                |j| ctx.leader_key(sections[j as usize]),
            );
            usize::from(new)
        })
        .sum();
    static COUNTER: Counter = Counter::new("icf_round");
    COUNTER.increment();
    count
}

/// Use a fresh SipHash key for each graph. Only equality of digests,
/// never their numerical order, affects the choice of representatives.
pub fn new_key() -> [u8; 16] {
    let mut key = [0u8; 16];
    getrandom::fill(&mut key).unwrap_or_else(|err| fatal!("cannot get random bytes: {err}"));
    key
}

/// Install the leader of each section and return the number of classes.
/// A format may keep additional members whose addresses must be unique.
pub fn find_leaders<C: Icf>(ctx: &C, timers: &Timers, sections: &[C::Section]) -> usize {
    if sections.is_empty() {
        return 0;
    }
    let key = new_key();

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

    // Without edges the initial digests fully describe the sections.
    let classes = if edges.iter().all(|block| block.values.is_empty()) {
        count_num_classes(ctx, &digests, sections, &mut map)
    } else {
        let _t = timers.start("propagate");
        // Digests of vertices with outgoing edges keep changing even after
        // the partition stabilizes. Compare class counts between rounds.
        let mut num_classes = 0;
        let mut scratch: Vec<_> = repeat_n(Digest::default(), digests.len()).collect();
        loop {
            // count_num_classes is as expensive as propagate, so we propagate
            // a few times before counting the number of distinct groups.
            propagate(&key, &mut digests, &mut scratch, &edges);
            propagate(&key, &mut digests, &mut scratch, &edges);
            propagate(&key, &mut digests, &mut scratch, &edges);

            let n = count_num_classes(ctx, &digests, sections, &mut map);
            if n == num_classes || n == sections.len() {
                break n;
            }
            num_classes = n;
        }
    };

    // Free the blocks' edge lists in parallel after propagation.
    edges.into_par_iter().with_min_len(128).for_each(drop);

    // The last counting round also elected a leader for each digest.
    let _t = timers.start("group");
    sections.par_iter().zip(&digests).for_each(|(&r, &digest)| {
        let leader = sections[map.find(digest, |j| digests[j as usize]) as usize];
        ctx.set_leader(r, leader);
    });
    classes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn look_ahead_eight_edges() {
        // 0 -> 1 -> ... -> 10, where 10 refers to itself. Vertex 11
        // has the same initial digest as 10 but eight direct edges to 10.
        let edges = Edges {
            values: (1..=10).chain([10; 9]).collect(),
            indices: std::array::from_fn(|i| if i <= 11 { i as u32 } else { 19 }),
        };
        let mut digests = vec![Digest::default(); 12];
        digests[10].lo = 1;
        digests[11].lo = 1;
        let mut scratch = vec![Digest::default(); digests.len()];
        propagate(&[0; 16], &mut digests, &mut scratch, &[edges]);

        // Vertex 2 can see 10 in one round. Vertices 0 and 1 cannot.
        // The self-loop and the eight direct edges must remain distinct.
        assert_eq!(digests[0], digests[1]);
        assert_ne!(digests[1], digests[2]);
        assert_ne!(digests[10], digests[11]);
    }

    #[test]
    fn chains_ending_at_branches_and_cycles() {
        // Each vertex lists its outgoing edges and its expected leader.
        struct Graph(Vec<(Vec<u32>, u32)>);

        impl Icf for Graph {
            type Section = u32;

            fn compute_digest(&self, _: &[u8; 16], i: u32, edges: &mut Vec<u32>) -> Digest {
                let targets = &self.0[i as usize].0;
                edges.extend_from_slice(targets);
                Digest { hi: 0, lo: targets.len() as u64 }
            }

            fn leader_key(&self, i: u32) -> impl Ord {
                i
            }

            fn set_leader(&self, i: u32, leader: u32) {
                assert_eq!(leader, self.0[i as usize].1, "vertex {i}");
            }
        }

        // A self-loop and a two-vertex cycle unfold to the same tree.
        // The three branches point to a cycle and a leaf in two orders.
        let mut graph = Graph(vec![
            (vec![0], 0),
            (vec![2], 0),
            (vec![1], 0),
            (vec![], 3),
            (vec![0, 3], 4),
            (vec![3, 1], 5),
            (vec![2, 3], 4),
        ]);

        // Extend all three branches with chains spanning several blocks.
        for _ in 0..128 {
            let i = graph.0.len() as u32;
            graph.0.push((vec![i - 3], i));
            graph.0.push((vec![i - 2], i + 1));
            graph.0.push((vec![i - 1], i));
        }
        let sections: Vec<_> = (0..graph.0.len() as u32).collect();
        assert_eq!(find_leaders(&graph, &Timers::new(), &sections), 4 + 2 * 128);
    }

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
        let mut map = DigestMap::new(3);
        let d = Digest::default();
        let key = |i: u32| [2, 0, 1][i as usize];
        let (slot, new) = map.insert(d, 2, |_| d, key);
        assert!(new);
        assert_eq!(map.insert(d, 1, |_| d, key), (slot, false));
        assert_eq!(map.insert(d, 0, |_| d, key), (slot, false));
        assert_eq!(map.find(d, |_| d), 1);

        map.next_round();
        assert!(map.insert(d, 0, |_| d, key).1);
        assert!(!map.insert(d, 2, |_| d, key).1);
        assert_eq!(map.find(d, |_| d), 2);
        let groups = map.finish();
        assert_eq!(groups.get(slot), 2);
        groups.set(slot, 17);
        assert_eq!(groups.get(slot), 17);
    }

    #[test]
    fn full_table_still_accepts_existing_digests() {
        let map = DigestMap::new(1);
        let get = |i: u32| Digest { hi: u64::from(i % 3), lo: u64::MAX };
        let insert = |i| map.try_insert(get(i), i, get, |j| j);
        let (slot, _) = insert(3).unwrap();
        assert!(insert(1).unwrap().1);
        assert_eq!(insert(2), None);
        assert_eq!(insert(0), Some((slot, false)));
        assert_eq!(map.find(get(0), get), 0);
    }

    #[test]
    fn same_slot_and_tag_still_compare_the_whole_digest() {
        let map = DigestMap::new(3);
        let digests = [
            Digest { hi: 0, lo: u64::MAX },
            Digest { hi: 8, lo: u64::MAX },
            Digest { hi: 0, lo: u64::MAX - 1 },
        ];
        let get = |i: u32| digests[i as usize];
        for i in 0..3 {
            assert!(map.insert(get(i), i, get, |j| j).1);
        }
        for i in 0..3 {
            assert_eq!(map.find(get(i), get), i);
        }
    }

    #[test]
    fn concurrent_insertion_elects_one_leader_per_digest() {
        let digests: Vec<_> = (0..4096).map(|i| Digest { hi: i % 17, lo: 0 }).collect();
        let map = DigestMap::new(digests.len());
        let get = |i: u32| digests[i as usize];
        let entries: Vec<_> = (0..digests.len() as u32)
            .into_par_iter()
            .map(|i| map.insert(get(i), i, get, std::cmp::Reverse))
            .collect();
        assert_eq!(entries.iter().filter(|(_, new)| *new).count(), 17);
        let leaders = map.finish();
        let last = digests.len() as u32 - 1;
        for (i, (slot, _)) in entries.into_iter().enumerate() {
            assert_eq!(leaders.get(slot), last - (last - i as u32) % 17);
        }
    }
}
