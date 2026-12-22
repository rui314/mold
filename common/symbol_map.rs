//! A shard of the global symbol name index. Each input name is hashed
//! once while reading the file. Gather processes the shards in parallel,
//! with a single writer per shard.

use hashbrown::HashTable;

use crate::hyperloglog::HyperLogLog;

pub const NUM_SHARDS: usize = 64;

#[inline]
pub fn hash_key(key: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(key)
}

#[inline]
pub fn shard_of(hash: u64) -> usize {
    hash as usize % NUM_SHARDS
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

#[cfg(test)]
mod tests {
    use super::*;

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
        *shard.get_mut(hash, b"other").unwrap() += 1;
        assert_eq!(shard.get(hash, b"other"), Some(2));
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
