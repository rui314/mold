//! Intern global symbol names in parallel. Readers partition the names
//! by hash and record the input slot that needs each ID. Each
//! shard then has a single writer, both for the name index and for its
//! share of the input slots.

use std::sync::atomic::{AtomicUsize, Ordering};

use hashbrown::HashTable;
use rayon::prelude::*;

use crate::hyperloglog::HyperLogLog;
use crate::mem::madvise_hugepage_for_vec;
use crate::parallel::SyncUnsafeCell;

pub const NUM_SHARDS: usize = 64;

#[inline]
pub fn hash_key(key: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(key)
}

#[inline]
pub fn shard_of(hash: u64) -> usize {
    hash as usize % NUM_SHARDS
}

struct Pending<S> {
    key: &'static [u8],
    hash: u64,
    slot: S,
}

/// One reader's names and the input slots that will receive their IDs.
/// A slot is usually a mutable reference. ELF also records slots while
/// reading files, before the files have moved into the context.
pub struct Bins<S>(Vec<Vec<Pending<S>>>);

impl<S> Default for Bins<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Bins<S> {
    pub fn new() -> Self {
        Self((0..NUM_SHARDS).map(|_| Vec::new()).collect())
    }

    #[inline]
    pub fn record(&mut self, key: &'static [u8], slot: S) {
        let hash = hash_key(key);
        self.0[shard_of(hash)].push(Pending { key, hash, slot });
    }
}

// The low bits selected the shard, so they are constant within it.
// Mix in higher bits for hash table buckets and HyperLogLog registers.
// A plain right shift would lose the high bits used for lookup tags.
fn table_hash(hash: u64) -> u64 {
    hash ^ (hash >> NUM_SHARDS.trailing_zeros())
}

fn estimate_num_symbols(hashes: impl Iterator<Item = u64>) -> usize {
    let mut sketch = HyperLogLog::default();
    sketch.extend(hashes.map(table_hash));
    sketch.cardinality() as usize
}

// A key can include a version suffix that isn't part of the symbol's
// name. Keep it with the ID so a lookup needn't fetch the symbol.
#[derive(Debug)]
struct Entry<Id> {
    hash: u64,
    key: &'static [u8],
    id: Id,
}

#[derive(Debug)]
pub struct ShardMap<Id>(HashTable<Entry<Id>>);

impl<Id> Default for ShardMap<Id> {
    fn default() -> Self {
        Self(HashTable::new())
    }
}

impl<Id: Copy> ShardMap<Id> {
    /// Names often occur in many files. Reserve space for the estimated
    /// number of distinct names to avoid touching unnecessary pages.
    pub fn reserve(&mut self, count: usize, hashes: impl Iterator<Item = u64>) {
        let estimate = estimate_num_symbols(hashes);
        // HyperLogLog already overestimates by about 10%.
        self.0.reserve(count.min(estimate), |e| table_hash(e.hash));
    }

    #[inline]
    pub fn get(&self, hash: u64, key: &[u8]) -> Option<Id> {
        self.0.find(table_hash(hash), |e| e.hash == hash && e.key == key).map(|e| e.id)
    }

    /// The key may be temporary. Only a new entry needs a persistent
    /// copy of the bytes, which the caller provides along with its ID.
    #[inline]
    pub fn intern(
        &mut self,
        hash: u64,
        key: &[u8],
        add: impl FnOnce() -> (&'static [u8], Id),
    ) -> Id {
        self.0
            .entry(table_hash(hash), |e| e.hash == hash && e.key == key, |e| table_hash(e.hash))
            .or_insert_with(|| {
                let (stored, id) = add();
                debug_assert_eq!(stored, key);
                Entry { hash, key: stored, id }
            })
            .get()
            .id
    }

    pub fn get_mut(&mut self, hash: u64, key: &[u8]) -> Option<&mut Id> {
        self.0.find_mut(table_hash(hash), |e| e.hash == hash && e.key == key).map(|e| &mut e.id)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Id> {
        self.0.iter_mut().map(|e| &mut e.id)
    }
}

/// Name index for a flat vector of symbols. Each shard can keep
/// additional information about its symbols, e.g. ELF's global ranges.
#[derive(Debug)]
pub struct SymbolMap<Id, D = ()> {
    shards: Vec<ShardMap<Id>>,
    data: Vec<D>,
}

impl<Id, D: Default> Default for SymbolMap<Id, D> {
    fn default() -> Self {
        Self {
            shards: (0..NUM_SHARDS).map(|_| ShardMap::default()).collect(),
            data: (0..NUM_SHARDS).map(|_| D::default()).collect(),
        }
    }
}

impl<Id: Copy, D> SymbolMap<Id, D> {
    pub fn data(&self) -> &[D] {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut [D] {
        &mut self.data
    }

    pub fn lookup(&self, key: &[u8]) -> Option<Id> {
        let hash = hash_key(key);
        self.shards[shard_of(hash)].get(hash, key)
    }

    /// Intern a single key outside a batch. The caller only needs to
    /// arrange permanent storage if the name is new.
    pub fn intern<T>(
        &mut self,
        symbols: &mut Vec<T>,
        key: &[u8],
        store: impl FnOnce() -> &'static [u8],
        create: impl FnOnce(&mut D, usize, &'static [u8]) -> (Id, T),
    ) -> Id {
        let hash = hash_key(key);
        let i = shard_of(hash);
        self.shards[i].intern(hash, key, || {
            let key = store();
            let (id, sym) = create(&mut self.data[i], symbols.len(), key);
            symbols.push(sym);
            (key, id)
        })
    }
}

impl<Id: Copy + Send, D: Send> SymbolMap<Id, D> {
    /// Assign an ID to each input slot. Create a symbol only on the
    /// first occurrence of a key. Reserve room for the local symbols
    /// that follow so they won't cause a copy of all the globals.
    pub fn gather<T: Default + Send + Sync, S: Send>(
        &mut self,
        symbols: &mut Vec<T>,
        batches: Vec<Bins<S>>,
        additional: usize,
        create: impl Fn(&mut D, usize, &'static [u8]) -> (Id, T) + Sync,
        assign: impl Fn(S, Id) + Sync,
    ) {
        // Transpose the vectors, moving just their headers. A shard
        // now owns its slots and can write them without synchronization.
        let mut bins: Vec<_> = (0..NUM_SHARDS).map(|_| Vec::with_capacity(batches.len())).collect();
        for batch in batches {
            for (shard, bin) in bins.iter_mut().zip(batch.0) {
                shard.push(bin);
            }
        }

        // Even if every key is new we need at most one slot per name.
        let count: usize = bins.iter().flatten().map(Vec::len).sum();
        let first = symbols.len();
        let capacity = symbols.capacity();
        symbols.reserve(count.saturating_add(additional));
        if symbols.capacity() != capacity {
            madvise_hugepage_for_vec(symbols);
        }
        let slots = SyncUnsafeCell::from_mut(symbols.spare_capacity_mut());
        let next = AtomicUsize::new(0);

        (&mut self.shards, &mut self.data, bins).into_par_iter().for_each(|(shard, data, bins)| {
            let count: usize = bins.iter().map(Vec::len).sum();
            shard.reserve(count, bins.iter().flatten().map(|p| p.hash));

            // Claim at most 256 slots at a time to amortize the shared
            // counter. The last block needs at most one per remaining name.
            let mut block = &mut [][..];
            let mut index = 0;
            for (i, p) in bins.into_iter().flatten().enumerate() {
                let id = shard.intern(p.hash, p.key, || {
                    if block.is_empty() {
                        let n = 256.min(count - i);
                        let start = next.fetch_add(n, Ordering::Relaxed);
                        index = first + start;
                        assert!(index + n < u32::MAX as usize, "too many symbols");
                        // SAFETY: the atomic counter gives this shard
                        // exclusive access to all n consecutive slots.
                        block = unsafe { SyncUnsafeCell::as_mut_slice(&slots[start..start + n]) };
                    }
                    let (id, sym) = create(data, index, p.key);
                    block.split_off_first_mut().unwrap().write(sym);
                    index += 1;
                    (p.key, id)
                });
                assign(p.slot, id);
            }

            // No name refers to the unused tail of a shard's last block.
            for slot in block {
                slot.write(T::default());
            }
        });

        // SAFETY: all writers have finished and initialized every slot
        // they claimed, including the unused tails.
        unsafe { symbols.set_len(first + next.into_inner()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gather_fills_input_slots_across_multiple_blocks() {
        // Use enough names to allocate more than one block per shard.
        let keys: &'static [_] = Vec::leak((0..32768u32).map(u32::to_le_bytes).collect());
        let mut ids = vec![0; keys.len()];
        let batches = keys
            .chunks(1024)
            .zip(ids.chunks_mut(1024))
            .map(|(keys, slots)| {
                let mut bin = Bins::new();
                for (key, slot) in keys.iter().zip(slots) {
                    bin.record(key, slot);
                }
                bin
            })
            .collect();

        let mut map = SymbolMap::<usize>::default();
        let mut symbols = Vec::new();
        map.gather(&mut symbols, batches, 0, |_, i, key| (i, key), |slot, id| *slot = id);
        for (key, id) in keys.iter().zip(ids) {
            assert_eq!(map.lookup(key), Some(id));
            assert_eq!(symbols[id], key);
        }
    }

    #[test]
    fn a_hash_match_still_checks_the_name() {
        let mut shard = ShardMap::default();
        let hash = hash_key(b"first");
        let first = shard.intern(hash, b"first", || (b"first", 0));
        let second = shard.intern(hash, b"other", || (b"other", 1));
        assert_ne!(first, second);
        assert_eq!(shard.intern(hash, b"first", || unreachable!()), first);
        assert_eq!(shard.intern(hash, b"other", || unreachable!()), second);
        assert_eq!(shard.get(hash, b"third"), None);
        assert_eq!(shard.get(hash, b"other"), Some(1));
        assert_eq!(shard.get(hash, b"first"), Some(0));
    }

    #[test]
    fn estimate_distinct_names_in_one_shard() {
        // Multiplying by an odd constant leaves the low six bits
        // identical and limits the estimate to about 1650 names.
        let hashes =
            (0u64..50_000).map(|i| hash_key(&i.to_le_bytes()) << NUM_SHARDS.trailing_zeros());
        let estimate = estimate_num_symbols(hashes);
        assert!((45_000..65_000).contains(&estimate), "estimate {estimate}");
    }

    #[test]
    fn shard_hash_distributes_buckets_and_lookup_tags() {
        for shard in 0..NUM_SHARDS as u64 {
            let mut buckets = [false; NUM_SHARDS];
            for i in 0..NUM_SHARDS as u64 {
                let hash = i * NUM_SHARDS as u64 + shard;
                assert_eq!(shard_of(hash), shard as usize);
                buckets[table_hash(hash) as usize % NUM_SHARDS] = true;
            }
            assert!(buckets.into_iter().all(|used| used));

            // hashbrown uses the top seven bits of a usize as a tag.
            let shift = usize::BITS - 7;
            let mut tags = [false; 128];
            for i in 0..128 {
                let hash = table_hash((i << shift) | shard);
                tags[(hash as usize) >> shift] = true;
            }
            assert!(tags.into_iter().all(|used| used));
        }
    }
}
