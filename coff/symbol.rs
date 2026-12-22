//! The global symbol table. While parsing, each file records definitions
//! and references in input order. Gather partitions these names by hash.
//! Each shard fills in the symbol IDs for its names across all files,
//! then uses the same partition to choose the prevailing definitions.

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

// A hash match always requires a full comparison of the symbol names.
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

    pub fn raw(self) -> u32 {
        self.0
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

/// The names of an input are needed only until interning.
pub struct ParsedSymbol {
    // Hash the name while parsing it, when its bytes are still in cache.
    hash: u32,
    pub name: &'static [u8],
    pub raw: u32,
    pub kind: Kind,
}

impl ParsedSymbol {
    pub fn new(name: &'static [u8], raw: u32, kind: Kind) -> Self {
        Self { name, hash: name_hash(name), raw, kind }
    }
}

/// A file's view of one global. The ID lives in the file's symbol
/// array, indexed by the same raw number used in relocations.
pub struct Global {
    pub raw: u32,
    pub kind: Kind,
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
    binding: Binding<SymbolId>,
    pub origin: Origin,
    pub addr: Option<Address>,
    pub referenced: AtomicBool,
    pub lto_preserved: bool,
}

impl Symbol {
    fn new(name: &'static [u8]) -> Self {
        Self {
            name,
            binding: Binding::Undefined,
            origin: Origin::Undefined,
            addr: None,
            referenced: AtomicBool::new(false),
            lto_preserved: false,
        }
    }

    pub fn owner(&self) -> Option<Definition> {
        if let Binding::Definition(def) = self.binding { Some(def) } else { None }
    }

    pub fn set_owner(&mut self, def: Definition) {
        self.binding = Binding::Definition(def);
    }

    pub fn weak_target(&self) -> Option<SymbolId> {
        if let Binding::WeakReference(id) = self.binding { Some(id) } else { None }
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
    weak_references: Vec<(SymbolId, Definition)>,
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
                    (sym.weak_target().is_none() && names.contains_key(name))
                        .then_some((name, SymbolId::new(i, j)))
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
    name: &'static [u8],
    hash: u32,
    target: &'a mut SymbolId,
    binding: Binding<Definition>,
}

// In a parser slot a weak reference identifies its source in the
// input. In the resolved symbol it points to the shared public name.
#[derive(Clone, Copy)]
enum Binding<T> {
    Undefined,
    Definition(Definition),
    WeakReference(T),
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

    // Both the PDB and the map file sort the public symbols after
    // collection. Visit the shards in parallel and skip the private
    // entries that represent weak references to a public name.
    pub fn par_iter(&self) -> impl ParallelIterator<Item = &Symbol> {
        self.shards
            .par_iter()
            .flat_map_iter(|shard| shard.symbols.iter())
            .filter(|sym| sym.weak_target().is_none())
    }

    // Report each new import pointer once, including names that came
    // from directives instead of symbol tables.
    pub fn take_imports(&mut self) -> impl Iterator<Item = SymbolId> + '_ {
        self.shards.iter_mut().flat_map(|shard| shard.imports.drain(..))
    }

    /// Consume the parser's temporary names. Keep each symbol's kind
    /// and raw index in its input file, and write the ID directly into
    /// the table that relocations and weak external records use.
    pub fn gather(
        &mut self,
        files: &mut [InputFile],
        first: usize,
        parsed: Vec<Vec<ParsedSymbol>>,
    ) {
        let files = &mut files[first..];
        if files.is_empty() {
            return;
        }
        let batches: Vec<_> = files
            .par_iter_mut()
            .zip_eq(parsed)
            .enumerate()
            .with_min_len(64)
            .fold(
                || {
                    let bins: Vec<Vec<Slot>> = (0..SHARDS).map(|_| Vec::new()).collect();
                    (bins, HyperLogLog::default())
                },
                |(mut bins, mut sketch), (i, (file, names))| {
                    let file_id = FileId((first + i) as u32);
                    // Imports and bitcode have consecutive indices. Native
                    // objects also have local and auxiliary records to skip.
                    if file.symbols.is_empty() {
                        file.symbols = vec![SymbolId::AUX; names.len()];
                    }
                    file.globals.reserve_exact(names.len());
                    let mut ids = file.symbols.iter_mut();
                    let mut next = 0;
                    for (j, sym) in names.into_iter().enumerate() {
                        let ParsedSymbol { name, raw, hash, kind } = sym;
                        let target = ids.nth((raw - next) as usize).unwrap();
                        next = raw + 1;
                        file.globals.push(Global { raw, kind });
                        let def = Definition { file: file_id, index: j as u32 };
                        let binding = match kind {
                            Kind::Undefined | Kind::Optional => Binding::Undefined,
                            Kind::Weak(_, search) if search != IMAGE_WEAK_EXTERN_SEARCH_ALIAS => {
                                Binding::WeakReference(def)
                            }
                            _ => Binding::Definition(def),
                        };
                        sketch.insert(table_hash(hash));
                        bins[hash as usize % SHARDS].push(Slot { name, hash, target, binding });
                    }
                    (bins, sketch)
                },
            )
            .collect();

        let mut sketch = HyperLogLog::default();
        let mut bins: Vec<_> = (0..SHARDS).map(|_| Vec::with_capacity(batches.len())).collect();
        for (bins2, part) in batches {
            sketch = sketch.merged(&part);
            for (dest, src) in bins.iter_mut().zip(bins2) {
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
                let id = shard.intern(slot.hash, slot.name, |s| s);
                *slot.target = match slot.binding {
                    Binding::Definition(def) => {
                        shard.definitions.push((id, def));
                        id
                    }
                    Binding::WeakReference(def) => {
                        // Unlike SEARCH_ALIAS, this symbol is a reference
                        // with its own fallback, including when another
                        // weak external in the object points at it.
                        let private = SymbolId::new(id.shard(), shard.symbols.len());
                        shard.symbols.push(Symbol {
                            binding: Binding::WeakReference(id),
                            ..Symbol::new(slot.name)
                        });
                        shard.weak_references.push((private, def));
                        private
                    }
                    Binding::Undefined => id,
                };
            }
        });
    }

    // Each private symbol resides in the same shard as its public name.
    pub fn bind_weak_references(
        &mut self,
        bind: impl Fn(SymbolId, &Symbol, Definition) -> Origin + Sync,
    ) {
        self.shards.par_iter_mut().for_each(|shard| {
            for &(private, def) in &shard.weak_references {
                let id = shard.symbols[private.index()].weak_target().unwrap();
                let origin = bind(id, &shard.symbols[id.index()], def);
                shard.symbols[private.index()].origin = origin;
            }
        });
    }

    /// Ranking is local to a name. In particular there is no dependence on
    /// which worker happened to finish parsing a file first. After
    /// archive extraction, changed marks the files whose definitions
    /// may now outrank the current winner.
    pub fn resolve(
        &mut self,
        changed: Option<&[bool]>,
        select: impl Fn(SymbolId, &mut Symbol, Definition) + Sync,
    ) {
        self.shards.par_iter_mut().for_each(|shard| {
            if changed.is_none() {
                for sym in &mut shard.symbols {
                    if sym.owner().is_some() {
                        sym.binding = Binding::Undefined;
                    }
                    sym.origin = Origin::Undefined;
                }
            }
            for &(id, def) in &shard.definitions {
                if changed.is_none_or(|files| files[def.file.index()]) {
                    select(id, &mut shard.symbols[id.index()], def);
                }
            }
        });
    }

    /// Once imports and control-flow guard targets have been collected,
    /// the per-file globals and competing definitions are no longer needed.
    /// The map file still uses owner.file, but not the index into globals.
    /// Keep raw symbol IDs for relocation and debug information.
    pub fn release_input_symbols(&mut self, files: &mut [InputFile]) {
        self.shards.par_iter_mut().for_each(|shard| {
            shard.definitions = Vec::new();
            shard.weak_references = Vec::new();
        });
        files.par_iter_mut().for_each(|file| {
            file.globals = Vec::new();
            if !file.alive || file.object().is_none() {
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
        use crate::context::Context;
        use crate::input_files::Input;
        use crate::reader::parse_inputs;

        fn object(name: [u8; 8], count: u32) -> (Input, bool) {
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
            (input, false)
        }

        // Append a large object between two small ones. Its references
        // to a previously interned name must use the original symbol ID.
        let mut ctx = Context::<X86_64>::new(Default::default());
        parse_inputs(&mut ctx, rayon::iter::once(object(*b"existing", 1)));
        let old = ctx.symbols.lookup(b"existing").unwrap();
        let mut batch = Vec::new();
        batch.extend((0..256).map(|_| object(*b"repeated", 1)));
        batch.push(object(*b"existing", 4096));
        batch.extend((0..256).map(|_| object(*b"repeated", 1)));
        parse_inputs(&mut ctx, batch.into_par_iter());
        let files = &ctx.files;
        let table = &mut ctx.symbols;
        assert!(files[257].symbols.iter().all(|&id| id == old));
        let new = table.lookup(b"repeated").unwrap();
        assert_eq!(files[1].symbols, [new]);
        assert_eq!(files[513].symbols, [new]);
        table.resolve(None, |_, s, def| {
            assert!(s.owner().is_none_or(|prev| prev < def));
            s.set_owner(def);
        });
        assert_eq!(table[old].owner(), Some(Definition { file: FileId(257), index: 4095 }));
        assert_eq!(table[new].owner(), Some(Definition { file: FileId(513), index: 0 }));

        // A default library can be loaded after the first C++ lookup.
        // Extend the index without inserting old entries a second time.
        let mut names = MangledNames::default();
        let x = table.intern(b"x");
        let y = table.intern(b"y");
        let cpp_y = table.intern(b"?y@@3HA");
        names.find(table, [x].into_iter());
        assert!(names.get(b"x").is_empty());
        assert!(!names.names.contains_key(b"y".as_slice()));
        let first = files.len();
        for _ in 0..2 {
            parse_inputs(&mut ctx, rayon::iter::once(object(*b"?x@@3HA\0", 1)));
            names.find(&ctx.symbols, [x].into_iter());
            assert_eq!(names.get(b"x"), ctx.files[first].symbols);
        }
        // A new request can refer to an existing symbol.
        names.find(&ctx.symbols, [y].into_iter());
        assert_eq!(names.get(b"y"), &[cpp_y]);
        assert_eq!(names.get(b"x"), ctx.files[first].symbols);
    }

    #[test]
    fn global_ids_skip_locals_and_auxiliaries() {
        use crate::arch::X86_64;
        use crate::coff::*;
        use crate::context::Context;
        use crate::input_files::Input;
        use crate::reader::parse_inputs;

        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            symbol_offset: U32::new(size_of::<FileHeader>() as u32),
            num_symbols: U32::new(6),
            ..Default::default()
        };
        let local = Symbol16 {
            name: *b"internal",
            storage_class: IMAGE_SYM_CLASS_STATIC,
            num_aux: 1,
            ..Default::default()
        };
        let weak = Symbol16 {
            name: *b"weakname",
            storage_class: IMAGE_SYM_CLASS_WEAK_EXTERNAL,
            num_aux: 1,
            ..Default::default()
        };
        let mut aux = [0; 18];
        aux[0] = 4;
        aux[4] = IMAGE_WEAK_EXTERN_SEARCH_ALIAS as u8;
        let symbol = Symbol16 {
            name: *b"fallback",
            storage_class: IMAGE_SYM_CLASS_EXTERNAL,
            ..Default::default()
        };
        let data = [
            header.as_bytes(),
            local.as_bytes(),
            &[0; 18],
            weak.as_bytes(),
            &aux,
            symbol.as_bytes(),
            symbol.as_bytes(),
            &[0; 4],
        ]
        .concat();
        let input = Input { name: b"test.obj", archive: None, data: leak_bytes(data) };
        let mut ctx = Context::<X86_64>::new(Default::default());
        parse_inputs(&mut ctx, rayon::iter::once((input, false)));
        let file = &ctx.files[0];
        let a = ctx.symbols.lookup(b"weakname").unwrap();
        let b = ctx.symbols.lookup(b"fallback").unwrap();
        assert_ne!(a, b);
        assert_eq!(file.symbols, [SymbolId::LOCAL, SymbolId::AUX, a, SymbolId::AUX, b, b]);
        assert_eq!(file.global_symbols().map(|(id, _)| id).collect::<Vec<_>>(), [a, b, b]);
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
