//! The global symbol table. While parsing, each file records definitions
//! and references in input order. Gather partitions these names by hash.
//! One worker then owns each partition, including all definitions of the
//! same symbol, both for interning and for choosing a prevailing definition.

use std::ops::{Index, IndexMut};
use std::sync::atomic::AtomicBool;

use hashbrown::{HashMap, HashTable};
use mold_common::bytes::{display, split_once};
use mold_common::error;
use mold_common::hyperloglog::HyperLogLog;
use mold_common::mem::leak_bytes;
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::arch::Address;
use crate::coff::IMAGE_WEAK_EXTERN_SEARCH_ALIAS;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::SectionId;

const SHARDS: usize = 256;

// A 32-bit hash fits in the padding in Global. Interning checks the
// complete name on a match, including when two names have the same hash.
fn name_hash(name: &[u8]) -> u32 {
    xxh3_64(name) as u32
}

// All hashes in a shard have the same low bits. Mix in higher bits for
// hashbrown's bucket index and put the original hash in the top half
// for the lookup tag and HyperLogLog.
fn table_hash(hash: u32) -> u64 {
    let low = hash ^ (hash >> SHARDS.trailing_zeros());
    (u64::from(hash) << 32) | u64::from(low)
}

/// The low bits identify the shard. The other bits index its symbols.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct SymbolId(u32);

impl SymbolId {
    pub const LOCAL: Self = Self(u32::MAX);
    pub const AUX: Self = Self(u32::MAX - 1);

    fn new(shard: usize, index: usize) -> Self {
        assert!(index < u32::MAX as usize / SHARDS);
        Self((index * SHARDS + shard) as u32)
    }

    fn shard(self) -> usize {
        self.0 as usize % SHARDS
    }

    fn index(self) -> usize {
        self.0 as usize / SHARDS
    }

    pub fn is_global(self) -> bool {
        self.0 < Self::AUX.0
    }
}

/// What a particular file says about a name, before symbol resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Undefined,
    /// COFF weak external, with the index of the fallback and the search type.
    Weak(u32, u32),
    Optional,
    Defined(u32, u32),
    Common(u32),
    Absolute(u32),
    Import(bool),
    Bitcode,
    /// With the Microsoft ABI a vftable can be either the COMDAT
    /// itself or an alias into a larger COMDAT containing RTTI.
    ComdatBitcode {
        alias: bool,
    },
    WeakBitcode,
}

impl Kind {
    pub fn is_definition(self) -> bool {
        !matches!(self, Self::Undefined | Self::Weak(..) | Self::Optional)
    }

    /// Several bitcode files may supply a copy. A regular definition
    /// overrides a weak one but conflicts with a COMDAT.
    pub fn is_coalescible_bitcode(self) -> bool {
        matches!(self, Self::WeakBitcode | Self::ComdatBitcode { .. })
    }
}

pub struct Global {
    // Hash the name while parsing it, when its bytes are still in cache.
    hash: u32,
    pub name: &'static [u8],
    pub raw: u32,
    pub id: SymbolId,
    pub kind: Kind,
}

impl Global {
    pub fn new(name: &'static [u8], raw: u32, kind: Kind) -> Self {
        Self { name, hash: name_hash(name), raw, id: SymbolId::AUX, kind }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Definition {
    pub file: FileId,
    pub index: u32,
}

impl Definition {
    pub fn kind(self, files: &[InputFile]) -> Kind {
        files[self.file.index()].globals[self.index as usize].kind
    }
}

/// What a global name resolves to. A weak external may point to another
/// global or to a local symbol in the file that supplied the fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    Undefined,
    Section(SectionId, u32),
    Absolute(u32),
    Common,
    Import(FileId, bool),
    Bitcode,
    Alias(SymbolId),
    LocalImport(SymbolId),
    Guard,
    ImageBase,
}

pub struct Symbol {
    pub name: &'static [u8],
    pub owner: Option<Definition>,
    pub origin: Origin,
    pub addr: Option<Address>,
    pub referenced: AtomicBool,
    pub lto_preserved: bool,
}

impl Symbol {
    fn new(name: &'static [u8]) -> Self {
        Self {
            name,
            owner: None,
            origin: Origin::Undefined,
            addr: None,
            referenced: AtomicBool::new(false),
            lto_preserved: false,
        }
    }

    pub fn report_duplicate(&self, first: &InputFile, second: &InputFile) {
        error!(
            "duplicate symbol: {}\n>>> defined in {}\n>>> defined in {}",
            display(self.name),
            first.input,
            second.input
        );
    }
}

// Store the key with the ID so interning a repeated name doesn't
// need to fetch a Symbol before it can compare the names.
struct Entry {
    hash: u32,
    name: &'static [u8],
    id: SymbolId,
}

#[derive(Default)]
struct Shard {
    table: HashTable<Entry>,
    symbols: Vec<Symbol>,
    definitions: Vec<(SymbolId, Definition)>,
    weak_references: Vec<Definition>,
    imports: Vec<SymbolId>,
}

impl Shard {
    fn intern<'a>(
        &mut self,
        hash: u32,
        name: &'a [u8],
        save: impl FnOnce(&'a [u8]) -> &'static [u8],
    ) -> SymbolId {
        let entry = self.table.entry(
            table_hash(hash),
            |ent| ent.hash == hash && ent.name == name,
            |ent| table_hash(ent.hash),
        );
        entry
            .or_insert_with(|| {
                let name = save(name);
                let id = SymbolId::new(hash as usize % SHARDS, self.symbols.len());
                if name.starts_with(b"__imp_") {
                    self.imports.push(id);
                }
                self.symbols.push(Symbol::new(name));
                Entry { hash, name, id }
            })
            .get()
            .id
    }
}

// Search for all requested C++ names in one parallel pass. Most links
// have no requests. Even a large DLL usually needs only a few names, so
// keep the matches rather than indexing every overload in every library.
#[derive(Default)]
pub struct MangledNames {
    names: HashMap<&'static [u8], Vec<SymbolId>>,
    indexed: Vec<usize>,
}

impl MangledNames {
    pub fn find(&mut self, symbols: &SymbolTable, ids: impl Iterator<Item = SymbolId>) {
        let old = self.names.len();
        for id in ids {
            let name = symbols[id].name;
            if !name.starts_with(b"?") && !name.contains(&b'@') {
                self.names.entry(name).or_default();
            }
        }
        if self.names.is_empty() {
            return;
        }

        // A new /entry from a library may match an earlier definition.
        // Otherwise inspect only the names added since the last search.
        if self.names.len() != old {
            self.names.values_mut().for_each(Vec::clear);
            self.indexed = vec![0; symbols.shards.len()];
        }
        let names = &self.names;
        let found: Vec<_> = symbols
            .shards
            .par_iter()
            .zip(&mut self.indexed)
            .enumerate()
            .flat_map_iter(|(i, (shard, start))| {
                let first = std::mem::replace(start, shard.symbols.len());
                shard.symbols.iter().enumerate().skip(first).filter_map(move |(j, sym)| {
                    let rest = sym.name.strip_prefix(b"?")?;
                    let (name, _) = split_once(rest, b'@')?;
                    names.contains_key(name).then_some((name, SymbolId::new(i, j)))
                })
            })
            .collect();
        for (name, id) in found {
            self.names.get_mut(name).unwrap().push(id);
        }
    }

    pub fn get(&self, name: &[u8]) -> &[SymbolId] {
        self.names.get(name).map_or(&[], Vec::as_slice)
    }
}

pub struct SymbolTable {
    shards: Vec<Shard>,
}

struct Slot<'a> {
    global: &'a mut Global,
    def: Definition,
}

impl SymbolTable {
    pub fn new() -> Self {
        Self { shards: (0..SHARDS).map(|_| Shard::default()).collect() }
    }

    pub fn lookup(&self, name: &[u8]) -> Option<SymbolId> {
        let hash = name_hash(name);
        let shard = &self.shards[hash as usize % SHARDS];
        shard
            .table
            .find(table_hash(hash), |ent| ent.hash == hash && ent.name == name)
            .map(|ent| ent.id)
    }

    pub fn intern(&mut self, name: &[u8]) -> SymbolId {
        // Directive strings need a persistent copy only if this is the
        // first occurrence of the name. Object names already live in
        // mapped input files and can be used in place.
        let hash = name_hash(name);
        self.shards[hash as usize % SHARDS].intern(hash, name, |s| leak_bytes(s.to_vec()))
    }

    pub fn iter(&self) -> impl Iterator<Item = (SymbolId, &Symbol)> {
        self.shards.iter().enumerate().flat_map(|(s, shard)| {
            shard.symbols.iter().enumerate().map(move |(i, sym)| (SymbolId::new(s, i), sym))
        })
    }

    // Report each new import pointer once, including names that came
    // from directives instead of symbol tables.
    pub fn take_imports(&mut self) -> impl Iterator<Item = SymbolId> + '_ {
        self.shards.iter_mut().flat_map(|shard| shard.imports.drain(..))
    }

    /// Add a batch of files without changing any previously assigned id.
    /// Transposition moves only Vec headers. No lock or atomic
    /// operation is needed per symbol.
    pub fn gather(&mut self, files: &mut [InputFile], first: usize) {
        let files = &mut files[first..];
        if files.is_empty() {
            return;
        }

        // Each task groups globals by hash. Collect the batches in
        // input order so that symbol IDs and competing definitions do
        // not depend on which worker parsed each file. Avoid allocating
        // a set of shard vectors for every few small files.
        let batches: Vec<_> = files
            .par_iter_mut()
            .enumerate()
            .with_min_len(64)
            .fold(
                || {
                    let bins: Vec<Vec<Slot>> = (0..SHARDS).map(|_| Vec::new()).collect();
                    (bins, HyperLogLog::default())
                },
                |(mut bins, mut sketch), (i, file)| {
                    let file_id = FileId((first + i) as u32);
                    for (j, global) in file.globals.iter_mut().enumerate() {
                        let hash = global.hash;
                        sketch.insert(table_hash(hash));
                        let def = Definition { file: file_id, index: j as u32 };
                        bins[hash as usize % SHARDS].push(Slot { global, def });
                    }
                    (bins, sketch)
                },
            )
            .collect();

        let mut sketch = HyperLogLog::default();
        let mut bins: Vec<_> = (0..SHARDS).map(|_| Vec::with_capacity(batches.len())).collect();
        for (batch, part) in batches {
            sketch = sketch.merged(&part);
            for (dest, src) in bins.iter_mut().zip(batch) {
                dest.push(src);
            }
        }

        // The hash spreads distinct names evenly across the shards.
        // The estimate only affects capacity, even for skewed inputs.
        let estimate = sketch.cardinality() as usize / SHARDS;
        self.shards.par_iter_mut().zip(bins).for_each(|(shard, bins)| {
            let count: usize = bins.iter().map(Vec::len).sum();
            let reserve = count.min(estimate);
            shard.table.reserve(reserve, |ent| table_hash(ent.hash));
            shard.symbols.reserve_exact(reserve);

            for slot in bins.into_iter().flatten() {
                let sym = slot.global;
                sym.id = shard.intern(sym.hash, sym.name, |s| s);
                if sym.kind.is_definition()
                    || matches!(sym.kind, Kind::Weak(_, IMAGE_WEAK_EXTERN_SEARCH_ALIAS))
                {
                    shard.definitions.push((sym.id, slot.def));
                } else if matches!(sym.kind, Kind::Weak(..)) {
                    shard.weak_references.push(slot.def);
                }
            }
        });

        files.par_iter_mut().filter(|f| !f.symbols.is_empty()).for_each(|file| {
            for sym in &file.globals {
                file.symbols[sym.raw as usize] = sym.id;
            }
        });
    }

    /// SEARCH_LIBRARY and SEARCH_NOLIBRARY provide a fallback for just
    /// this reference, never for another object's undefined symbol or
    /// for /include. Keep the global ID for library searches, but point
    /// relocations at a private alias. Bind it after final resolution.
    pub fn allocate_weak_references(
        &mut self,
        files: &mut [InputFile],
    ) -> Vec<(SymbolId, Definition)> {
        let mut refs = vec![];
        for (i, shard) in self.shards.iter_mut().enumerate() {
            for def in shard.weak_references.drain(..) {
                let file = &mut files[def.file.index()];
                if file.alive {
                    let g = &file.globals[def.index as usize];
                    let slot = &mut file.symbols[g.raw as usize];
                    refs.push((*slot, def));
                    let name = shard.symbols[slot.index()].name;
                    *slot = SymbolId::new(i, shard.symbols.len());
                    shard.symbols.push(Symbol::new(name));
                }
            }
        }
        refs
    }

    /// Ranking is local to a name. In particular there is no dependence on
    /// which worker happened to finish parsing a file first. After
    /// archive extraction, changed marks the files whose definitions
    /// may now outrank the current winner.
    pub fn resolve(
        &mut self,
        changed: Option<&[bool]>,
        select: impl Fn(&mut Symbol, Definition) + Sync,
    ) {
        self.shards.par_iter_mut().for_each(|shard| {
            for sym in &mut shard.symbols {
                // A new directive can change the fallback for an
                // undefined name even when there is no new definition.
                if changed.is_none() || sym.owner.is_none() {
                    sym.owner = None;
                    sym.origin = Origin::Undefined;
                }
            }
            for &(id, def) in &shard.definitions {
                if changed.is_none_or(|files| files[def.file.index()]) {
                    select(&mut shard.symbols[id.index()], def);
                }
            }
        });
    }

    /// Once imports and control-flow guard targets have been collected,
    /// the per-file globals and competing definitions are no longer needed.
    /// The map file still uses owner.file, but not the index into globals.
    /// Keep raw symbol IDs for relocation and debug information.
    pub fn release_input_symbols(&mut self, files: &mut [InputFile]) {
        self.shards.par_iter_mut().for_each(|shard| shard.definitions = Vec::new());
        files.par_iter_mut().for_each(|file| {
            file.globals = Vec::new();
            if !file.alive {
                file.symbols = Vec::new();
            }
        });
    }

    pub fn update(&mut self, f: impl Fn(&mut Symbol) + Sync) {
        self.shards.par_iter_mut().for_each(|shard| {
            for sym in &mut shard.symbols {
                f(sym);
            }
        });
    }
}

impl Index<SymbolId> for SymbolTable {
    type Output = Symbol;

    #[inline]
    fn index(&self, id: SymbolId) -> &Symbol {
        &self.shards[id.shard()].symbols[id.index()]
    }
}

impl IndexMut<SymbolId> for SymbolTable {
    #[inline]
    fn index_mut(&mut self, id: SymbolId) -> &mut Symbol {
        &mut self.shards[id.shard()].symbols[id.index()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gather_preserves_input_order() {
        use crate::arch::X86_64;
        use crate::coff::*;
        use crate::input_files::Input;

        fn object(name: [u8; 8], count: u32) -> InputFile {
            let header = FileHeader {
                machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
                symbol_offset: U32::new(size_of::<FileHeader>() as u32),
                num_symbols: U32::new(count),
                ..Default::default()
            };
            let symbol = Symbol16 {
                name,
                section_number: U16::new(IMAGE_SYM_ABSOLUTE as u16),
                storage_class: IMAGE_SYM_CLASS_EXTERNAL,
                ..Default::default()
            };
            let mut data = header.as_bytes().to_vec();
            for _ in 0..count {
                data.extend_from_slice(symbol.as_bytes());
            }
            data.extend_from_slice(&4u32.to_le_bytes());
            let input = Input { name: b"test.obj", archive: None, data: leak_bytes(data) };
            InputFile::parse::<X86_64>(input, false).unwrap()
        }

        // Append a large object between two small ones. Its references
        // to a previously interned name must use the original symbol ID.
        let mut files = vec![object(*b"existing", 1)];
        let mut table = SymbolTable::new();
        table.gather(&mut files, 0);
        let old = table.lookup(b"existing").unwrap();
        // Include enough small objects for several parallel folds.
        files.extend((0..256).map(|_| object(*b"repeated", 1)));
        files.push(object(*b"existing", 4096));
        files.extend((0..256).map(|_| object(*b"repeated", 1)));
        table.gather(&mut files, 1);
        assert!(files[257].symbols.iter().all(|&id| id == old));
        let new = table.lookup(b"repeated").unwrap();
        assert_eq!(files[1].symbols, [new]);
        assert_eq!(files[513].symbols, [new]);
        table.resolve(None, |s, def| {
            assert!(s.owner.is_none_or(|prev| prev < def));
            s.owner = Some(def);
        });
        assert_eq!(table[old].owner, Some(Definition { file: FileId(257), index: 4095 }));
        assert_eq!(table[new].owner, Some(Definition { file: FileId(513), index: 0 }));

        // A default library can be loaded after the first C++ lookup.
        // Extend the index without inserting old entries a second time.
        let mut names = MangledNames::default();
        let x = table.intern(b"x");
        let y = table.intern(b"y");
        let cpp_y = table.intern(b"?y@@3HA");
        names.find(&table, [x].into_iter());
        assert!(names.get(b"x").is_empty());
        assert!(!names.names.contains_key(b"y".as_slice()));
        let first = files.len();
        for i in first..first + 2 {
            files.push(object(*b"?x@@3HA\0", 1));
            table.gather(&mut files, i);
            names.find(&table, [x].into_iter());
            assert_eq!(names.get(b"x"), files[first].symbols);
        }
        // A new request can refer to an existing symbol.
        names.find(&table, [y].into_iter());
        assert_eq!(names.get(b"y"), &[cpp_y]);
        assert_eq!(names.get(b"x"), files[first].symbols);
    }

    #[test]
    fn a_hash_match_still_checks_the_name() {
        let mut shard = Shard::default();
        let hash = name_hash(b"first");
        let first = shard.intern(hash, b"first", |s| s);
        let second = shard.intern(hash, b"other", |s| s);
        assert_ne!(first, second);
        assert_eq!(shard.intern(hash, b"first", |_| unreachable!()), first);
        assert_eq!(shard.intern(hash, b"other", |_| unreachable!()), second);
    }

    #[test]
    fn shard_hash_distributes_buckets_and_lookup_tags() {
        // Within a shard, every name would probe the same first bucket
        // in a table of this size if we used the original hash verbatim.
        for shard in 0..SHARDS as u32 {
            let mut buckets = [false; SHARDS];
            for i in 0..SHARDS as u32 {
                let hash = table_hash(i * SHARDS as u32 + shard);
                buckets[hash as usize % SHARDS] = true;
            }
            assert!(buckets.into_iter().all(|used| used));

            // hashbrown uses the top seven bits of a usize as a tag.
            let shift = usize::BITS - 7;
            let mut tags = [false; 128];
            for i in 0..128 {
                let hash = table_hash((i << (u32::BITS - 7)) | shard);
                tags[(hash as usize) >> shift] = true;
            }
            assert!(tags.into_iter().all(|used| used));
        }
    }
}
