//! Global symbols are stored in one vector, indexed directly by SymbolId.
//! Only the name index is sharded. Gather interns each shard independently,
//! then files compete for ownership of their symbols in parallel.

use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use hashbrown::{HashMap, HashTable};
use mold_common::bytes::{display, split_once};
use mold_common::error;
use mold_common::hyperloglog::HyperLogLog;
use mold_common::mem::{leak_bytes, madvise_hugepage_for_vec};
use mold_common::parallel::SyncUnsafeCell;
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::arch::Address;
use crate::coff::IMAGE_WEAK_EXTERN_SEARCH_ALIAS;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::SectionId;

const NUM_SHARDS: usize = 64;

fn shard_of(hash: u64) -> usize {
    hash as usize % NUM_SHARDS
}

// As in ELF, fold in higher bits for bucket placement. The low bits
// have already selected the shard and are the same for all its keys.
fn table_hash(hash: u64) -> u64 {
    hash ^ (hash >> NUM_SHARDS.trailing_zeros())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct SymbolId(u32);

impl SymbolId {
    pub const LOCAL: Self = Self(u32::MAX);
    pub const AUX: Self = Self(u32::MAX - 1);

    fn new(index: usize) -> Self {
        assert!(index < Self::AUX.0 as usize, "too many COFF symbols");
        Self(index as u32)
    }

    #[inline]
    fn index(self) -> usize {
        self.0 as usize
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
    hash: u64,
    pub name: &'static [u8],
    pub raw: u32,
    pub kind: Kind,
}

impl ParsedSymbol {
    pub fn new(name: &'static [u8], raw: u32, kind: Kind) -> Self {
        Self { name, hash: xxh3_64(name), raw, kind }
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
    // A temporary selection before section indices are compacted.
    // Keep it distinct from definitions made during archive extraction.
    Comdat(SectionId),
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
    binding: Binding,
    pub origin: Origin,
    pub addr: Option<Address>,
    pub referenced: AtomicBool,
    pub lto_preserved: bool,
}

#[derive(Clone, Copy)]
enum Binding {
    Undefined,
    Definition(Definition),
    WeakReference(SymbolId),
    Unused,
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

    fn is_public(&self) -> bool {
        matches!(self.binding, Binding::Undefined | Binding::Definition(_))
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
    hash: u64,
    name: &'static [u8],
    id: SymbolId,
}

#[derive(Default)]
struct Shard {
    table: HashTable<Entry>,
    imports: Vec<SymbolId>,
}

impl Shard {
    fn intern(
        &mut self,
        hash: u64,
        name: &[u8],
        add: impl FnOnce() -> (&'static [u8], SymbolId),
    ) -> SymbolId {
        self.table
            .entry(
                table_hash(hash),
                |ent| ent.hash == hash && ent.name == name,
                |ent| table_hash(ent.hash),
            )
            .or_insert_with(|| {
                let (name, id) = add();
                if name.starts_with(b"__imp_") {
                    self.imports.push(id);
                }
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
    indexed: usize,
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
            self.indexed = 0;
        }
        let found: Vec<_> = symbols
            .symbols
            .par_iter()
            .enumerate()
            .skip(self.indexed)
            .filter_map(|(i, sym)| {
                let rest = sym.name.strip_prefix(b"?")?;
                let (name, _) = split_once(rest, b'@')?;
                (sym.is_public() && self.names.contains_key(name)).then(|| (name, SymbolId::new(i)))
            })
            .collect();
        self.indexed = symbols.symbols.len();
        for (name, id) in found {
            self.names.get_mut(name).unwrap().push(id);
        }
        // Symbol IDs depend on scheduling. List ambiguous names in a
        // stable order in diagnostics.
        for ids in self.names.values_mut() {
            ids.sort_unstable_by_key(|&id| symbols[id].name);
        }
    }

    pub fn get(&self, name: &[u8]) -> &[SymbolId] {
        self.names.get(name).map_or(&[], Vec::as_slice)
    }
}

pub struct SymbolTable {
    symbols: Vec<Symbol>,
    shards: Vec<Shard>,
    weak_references: Vec<(SymbolId, Definition)>,
    locks: Vec<AtomicBool>,
}

struct Slot<'a> {
    name: &'static [u8],
    hash: u64,
    target: &'a mut SymbolId,
}

impl SymbolTable {
    pub fn new() -> Self {
        Self {
            symbols: Vec::new(),
            shards: (0..NUM_SHARDS).map(|_| Shard::default()).collect(),
            weak_references: Vec::new(),
            locks: Vec::new(),
        }
    }

    pub fn lookup(&self, name: &[u8]) -> Option<SymbolId> {
        let hash = xxh3_64(name);
        self.shards[shard_of(hash)]
            .table
            .find(table_hash(hash), |ent| ent.hash == hash && ent.name == name)
            .map(|ent| ent.id)
    }

    pub fn intern(&mut self, name: &[u8]) -> SymbolId {
        // Directive strings need a persistent copy only if this is the
        // first occurrence of the name. Object names already live in
        // mapped input files and can be used in place.
        let hash = xxh3_64(name);
        self.shards[shard_of(hash)].intern(hash, name, || {
            let name = leak_bytes(name.to_vec());
            let id = SymbolId::new(self.symbols.len());
            self.symbols.push(Symbol::new(name));
            (name, id)
        })
    }

    pub fn par_iter(&self) -> impl ParallelIterator<Item = &Symbol> {
        self.symbols.par_iter().filter(|sym| sym.is_public())
    }

    // Report each new import pointer once, including names that came
    // from directives instead of symbol tables.
    pub fn take_imports(&mut self) -> impl Iterator<Item = SymbolId> + '_ {
        self.shards.iter_mut().flat_map(|shard| shard.imports.drain(..))
    }

    /// Keep the raw symbol numbers for relocations. Since global symbols
    /// arrive in raw index order, each slot borrows a disjoint destination,
    /// even in the presence of local and auxiliary records.
    pub fn gather(
        &mut self,
        files: &mut [InputFile],
        first: usize,
        parsed: Vec<Vec<ParsedSymbol>>,
    ) {
        if first == files.len() {
            return;
        }
        let batches: Vec<_> = files[first..]
            .par_iter_mut()
            .zip_eq(parsed)
            .enumerate()
            .with_min_len(64)
            .fold(
                || {
                    let bins: Vec<Vec<Slot>> = (0..NUM_SHARDS).map(|_| Vec::new()).collect();
                    (bins, Vec::new())
                },
                |(mut bins, mut weak), (i, (file, names))| {
                    // Imports and bitcode have consecutive indices.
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
                        if let Kind::Weak(_, search) = kind
                            && search != IMAGE_WEAK_EXTERN_SEARCH_ALIAS
                        {
                            weak.push(Definition {
                                file: FileId((first + i) as u32),
                                index: j as u32,
                            });
                        }
                        bins[shard_of(hash)].push(Slot { name, hash, target });
                    }
                    (bins, weak)
                },
            )
            .collect();

        let mut weak = Vec::new();
        let mut bins: Vec<_> = (0..NUM_SHARDS).map(|_| Vec::with_capacity(batches.len())).collect();
        for (bins2, refs) in batches {
            weak.extend(refs);
            for (dest, src) in bins.iter_mut().zip(bins2) {
                dest.push(src);
            }
        }
        self.intern_slots(bins, weak.len());

        // SEARCH_ALIAS is a definition. Other weak externals each need
        // their own fallback, even when they share a public spelling.
        for def in weak {
            let file = &mut files[def.file.index()];
            let raw = file.globals[def.index as usize].raw;
            let target = &mut file.symbols[raw as usize];
            let private = SymbolId::new(self.symbols.len());
            self.symbols.push(Symbol {
                binding: Binding::WeakReference(*target),
                ..Symbol::new(self.symbols[target.index()].name)
            });
            self.weak_references.push((private, def));
            *target = private;
        }
    }

    fn intern_slots(&mut self, bins: Vec<Vec<Vec<Slot>>>, additional: usize) {
        // Like ELF, allocate symbols from a shared vector in 256-slot
        // blocks. A shard never needs more slots than it has names left.
        const BLOCK_SIZE: usize = 256;
        let count: usize = bins.iter().flatten().map(Vec::len).sum();
        let first = self.symbols.len();
        let capacity = self.symbols.capacity();
        self.symbols.reserve(count + additional);
        if self.symbols.capacity() != capacity {
            madvise_hugepage_for_vec(&self.symbols);
        }
        let slots = SyncUnsafeCell::from_mut(self.symbols.spare_capacity_mut());
        let next = AtomicUsize::new(0);
        self.shards.par_iter_mut().zip(bins).for_each(|(shard, bins)| {
            let count: usize = bins.iter().map(Vec::len).sum();
            let mut sketch = HyperLogLog::default();
            for slot in bins.iter().flatten() {
                sketch.insert(table_hash(slot.hash));
            }
            let estimate = sketch.cardinality() as usize;
            shard.table.reserve(count.min(estimate + estimate / 8), |ent| table_hash(ent.hash));

            let mut block = &mut [][..];
            let mut index = 0;
            for (i, slot) in bins.into_iter().flatten().enumerate() {
                *slot.target = shard.intern(slot.hash, slot.name, || {
                    if block.is_empty() {
                        let n = BLOCK_SIZE.min(count - i);
                        let start = next.fetch_add(n, Ordering::Relaxed);
                        index = first + start;
                        // SAFETY: the atomic counter gives this worker
                        // exclusive ownership of the entire block.
                        block = unsafe { SyncUnsafeCell::as_mut_slice(&slots[start..start + n]) };
                    }
                    let id = SymbolId::new(index);
                    index += 1;
                    block.split_off_first_mut().unwrap().write(Symbol::new(slot.name));
                    (slot.name, id)
                });
            }

            // Only the last block of each shard can have an unused tail.
            for slot in block {
                slot.write(Symbol { binding: Binding::Unused, ..Symbol::new(b"") });
            }
        });
        // SAFETY: the workers have joined and initialized every element
        // of every allocated block, including each unused tail.
        unsafe { self.symbols.set_len(first + next.load(Ordering::Relaxed)) };
    }

    pub fn bind_weak_references(&mut self, bind: impl Fn(SymbolId, &Symbol, Definition) -> Origin) {
        for &(private, def) in &self.weak_references {
            let id = self.symbols[private.index()].weak_target().unwrap();
            self.symbols[private.index()].origin = bind(id, &self.symbols[id.index()], def);
        }
    }

    pub fn clear_definitions(&mut self) {
        self.symbols.par_iter_mut().for_each(|sym| {
            if sym.owner().is_some() {
                sym.binding = Binding::Undefined;
            }
            sym.origin = Origin::Undefined;
        });
    }

    pub fn editor(&mut self) -> SymbolEditor<'_> {
        self.locks.resize_with(self.symbols.len(), || AtomicBool::new(false));
        SymbolEditor { symbols: SyncUnsafeCell::from_mut(&mut self.symbols), locks: &self.locks }
    }

    /// The map file still uses owner.file, but not the index into globals.
    /// Keep raw symbol IDs for relocation and debug information.
    pub fn release_input_symbols(&mut self, files: &mut [InputFile]) {
        self.weak_references = Vec::new();
        self.locks = Vec::new();
        files.par_iter_mut().for_each(|file| {
            file.globals = Vec::new();
            if !file.alive || file.object().is_none() {
                file.symbols = Vec::new();
            }
        });
    }

    pub fn update(&mut self, f: impl Fn(&mut Symbol) + Sync) {
        self.symbols.par_iter_mut().for_each(&f);
    }
}

// Resolution is file-parallel. Changing a symbol's definition and its
// origin must be atomic with respect to other candidates for that name.
// Keep the lock bytes outside the exclusively borrowed symbol records.
pub struct SymbolEditor<'a> {
    symbols: &'a [SyncUnsafeCell<Symbol>],
    locks: &'a [AtomicBool],
}

impl SymbolEditor<'_> {
    #[inline]
    pub fn with_symbol(&self, id: SymbolId, f: impl FnOnce(&mut Symbol)) {
        let lock = &self.locks[id.index()];
        while lock.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err()
        {
            while lock.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }

        struct Guard<'a>(&'a AtomicBool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        let _guard = Guard(lock);
        // SAFETY: the editor exclusively borrows the table and all
        // concurrent access to this slot takes the same lock.
        unsafe { f(&mut *self.symbols[id.index()].get()) };
    }
}

impl Index<SymbolId> for SymbolTable {
    type Output = Symbol;

    #[inline]
    fn index(&self, id: SymbolId) -> &Symbol {
        &self.symbols[id.index()]
    }
}

impl IndexMut<SymbolId> for SymbolTable {
    #[inline]
    fn index_mut(&mut self, id: SymbolId) -> &mut Symbol {
        &mut self.symbols[id.index()]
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
        assert!(table.par_iter().all(|s| !s.name.is_empty()));

        // The last definition in input order wins this test's election
        // regardless of which worker visits it first.
        let editor = table.editor();
        files.par_iter().enumerate().for_each(|(i, file)| {
            for (j, (id, _)) in file.global_symbols().enumerate() {
                let def = Definition { file: FileId(i as u32), index: j as u32 };
                editor.with_symbol(id, |s| {
                    if s.owner().is_none_or(|prev| prev < def) {
                        s.set_owner(def);
                    }
                });
            }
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
        let symbol = Symbol16 {
            name: *b"fallback",
            storage_class: IMAGE_SYM_CLASS_EXTERNAL,
            ..Default::default()
        };
        let input = |search| {
            let mut aux = [0; 18];
            aux[0] = 4;
            aux[4] = search as u8;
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
            (Input { name: b"test.obj", archive: None, data: leak_bytes(data) }, false)
        };
        let mut ctx = Context::<X86_64>::new(Default::default());
        parse_inputs(&mut ctx, rayon::iter::once(input(IMAGE_WEAK_EXTERN_SEARCH_ALIAS)));
        let file = &ctx.files[0];
        let a = ctx.symbols.lookup(b"weakname").unwrap();
        let b = ctx.symbols.lookup(b"fallback").unwrap();
        assert_ne!(a, b);
        assert_eq!(file.symbols, [SymbolId::LOCAL, SymbolId::AUX, a, SymbolId::AUX, b, b]);
        assert_eq!(file.global_symbols().map(|(id, _)| id).collect::<Vec<_>>(), [a, b, b]);

        // Weak references with private fallbacks still look up the same
        // public name. Neither fallback can overwrite the other.
        let searches = [IMAGE_WEAK_EXTERN_SEARCH_LIBRARY, IMAGE_WEAK_EXTERN_SEARCH_NOLIBRARY];
        parse_inputs(&mut ctx, searches.into_par_iter().map(input));
        let first = ctx.files[1].symbols[2];
        let second = ctx.files[2].symbols[2];
        assert_ne!(first, second);
        assert_eq!(ctx.symbols[first].weak_target(), Some(a));
        assert_eq!(ctx.symbols[second].weak_target(), Some(a));
        assert_eq!(ctx.symbols.par_iter().filter(|s| s.name == b"weakname").count(), 1);
    }

    #[test]
    fn a_hash_match_still_checks_the_name() {
        let mut shard = Shard::default();
        let hash = xxh3_64(b"first");
        let first = shard.intern(hash, b"first", || (b"first", SymbolId::new(0)));
        let second = shard.intern(hash, b"other", || (b"other", SymbolId::new(1)));
        assert_ne!(first, second);
        assert_eq!(shard.intern(hash, b"first", || unreachable!()), first);
        assert_eq!(shard.intern(hash, b"other", || unreachable!()), second);
    }

    #[test]
    fn shard_hash_distributes_buckets_and_lookup_tags() {
        // Within a shard, every name would probe the same first bucket
        // in a table of this size if we used the original hash verbatim.
        for shard in 0..NUM_SHARDS as u64 {
            let mut buckets = [false; NUM_SHARDS];
            for i in 0..NUM_SHARDS as u64 {
                let hash = table_hash(i * NUM_SHARDS as u64 + shard);
                buckets[hash as usize % NUM_SHARDS] = true;
            }
            assert!(buckets.into_iter().all(|used| used));

            // hashbrown uses the top seven bits of a usize as a tag.
            let shift = usize::BITS - 7;
            let mut tags = [false; 128];
            for i in 0..128 {
                let hash = table_hash((i << (usize::BITS - 7)) | shard);
                tags[(hash as usize) >> shift] = true;
            }
            assert!(tags.into_iter().all(|used| used));
        }
    }
}
