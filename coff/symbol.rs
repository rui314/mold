//! Global symbols are stored in one vector, indexed directly by SymbolId.
//! Only the name index is sharded. Gather interns each shard independently,
//! then files compete for ownership of their symbols in parallel.

use std::fmt;
use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicBool, Ordering};

use hashbrown::HashMap;
use mold_common::bytes::{display, split_once};
use mold_common::demangle::{demangle_cpp, demangle_rust};
use mold_common::error;
use mold_common::mem::leak_bytes;
use mold_common::parallel::SyncUnsafeCell;
use mold_common::symbol_map::{Bins, SymbolMap};
use msvc_demangler::DemangleFlags;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::coff::IMAGE_FILE_MACHINE_I386;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::SectionId;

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

/// Imports and LTO objects supply a dense list of names and bindings.
pub struct NamedSymbol {
    pub name: &'static [u8],
    pub kind: Kind,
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
    Chunk(crate::chunks::ChunkId),
    ChunkEnd(crate::chunks::ChunkId),
    AutoImport(SymbolId),
}

pub struct Symbol {
    pub name: &'static [u8],
    binding: Binding,
    pub origin: Origin,
    pub addr: Option<Address>,
    pub referenced: AtomicBool,
    pub lto_preserved: bool,
    pub lto_export_excluded: bool,
}

#[derive(Clone, Copy)]
enum Binding {
    Undefined,
    Definition(Definition),
    WeakReference(SymbolId),
    Unused,
}

impl Default for Symbol {
    fn default() -> Self {
        Self { binding: Binding::Unused, ..Self::new(b"") }
    }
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
            lto_export_excluded: false,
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

    pub fn define_synthetic(&mut self, origin: Origin) {
        self.binding = Binding::Undefined;
        self.origin = origin;
    }

    pub fn weak_target(&self) -> Option<SymbolId> {
        if let Binding::WeakReference(id) = self.binding { Some(id) } else { None }
    }

    pub fn report_duplicate(&self, first: &InputFile, second: &InputFile) {
        error!(
            "duplicate symbol: {}\n>>> defined in {}\n>>> defined in {}",
            self, first.input, second.input
        );
    }
}

// Only diagnostics use this spelling. Lookups, exports and the PDB
// need the exact name from the object file.
impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.name.strip_prefix(b"__imp_").unwrap_or(self.name);
        if error::demangle_enabled()
            && let Some(s) = demangle(name)
        {
            if name != self.name {
                f.write_str("__declspec(dllimport) ")?;
            }
            return f.write_str(&s);
        }
        f.write_str(&display(self.name))
    }
}

fn demangle(name: &[u8]) -> Option<String> {
    if name.starts_with(b"?") {
        return msvc_demangler::demangle(std::str::from_utf8(name).ok()?, DemangleFlags::llvm())
            .ok();
    }

    // The legacy Rust encoding is also a valid Itanium nested name.
    // Try Rust first for a complete path, but leave C++ function
    // signatures (which have a parameter list after the E) to C++.
    if (name.starts_with(b"_R") || name.starts_with(b"_ZN") && name.ends_with(b"E"))
        && let Some(s) = demangle_rust(name)
    {
        return Some(s);
    }
    demangle_cpp(name)
}

pub fn c_name<E: Target>(name: &[u8]) -> &[u8] {
    if E::MACHINE == IMAGE_FILE_MACHINE_I386 {
        name.strip_prefix(b"_").unwrap_or(name)
    } else {
        name
    }
}

// Search for all requested decorated names in one parallel pass. Most links
// have no requests. Even a large DLL usually needs only a few names, so
// keep the matches rather than indexing every overload in every library.
#[derive(Default)]
pub struct MangledNames {
    names: HashMap<&'static [u8], Vec<SymbolId>>,
    indexed: usize,
}

impl MangledNames {
    pub fn find<E: Target>(&mut self, symbols: &SymbolTable, ids: impl Iterator<Item = SymbolId>) {
        let old = self.names.len();
        for id in ids {
            let name = symbols[id].name;
            if !name.starts_with(b"?") && !name.contains(&b'@') {
                self.names.entry(c_name::<E>(name)).or_default();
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
                let name = if let Some(rest) = sym.name.strip_prefix(b"?") {
                    split_once(rest, b'@')?.0
                } else if E::MACHINE == IMAGE_FILE_MACHINE_I386 {
                    crate::i386::function_name(sym.name)?
                } else {
                    return None;
                };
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
    // Each shard also lists any new __imp_ symbols for resolve_fallbacks.
    names: SymbolMap<SymbolId, Vec<SymbolId>>,
    weak_references: Vec<(SymbolId, Definition)>,
    locks: Vec<AtomicBool>,
}

impl SymbolTable {
    pub fn new() -> Self {
        Self {
            symbols: Vec::new(),
            names: SymbolMap::default(),
            weak_references: Vec::new(),
            locks: Vec::new(),
        }
    }

    pub fn lookup(&self, name: &[u8]) -> Option<SymbolId> {
        self.names.lookup(name)
    }

    // On i386, C names have a leading underscore. Symbols in COFF
    // objects, /include and /alternatename are already decorated.
    pub fn intern_c<E: Target>(&mut self, name: &[u8]) -> SymbolId {
        if E::MACHINE == IMAGE_FILE_MACHINE_I386 {
            self.intern(&[b"_", name].concat())
        } else {
            self.intern(name)
        }
    }

    pub fn intern(&mut self, name: &[u8]) -> SymbolId {
        // Directive strings need a persistent copy only if this is the
        // first occurrence of the name. Object names already live in
        // mapped input files and can be used in place.
        self.names.intern(&mut self.symbols, name, || leak_bytes(name.to_vec()), Self::new_global)
    }

    fn new_global(
        imports: &mut Vec<SymbolId>,
        index: usize,
        name: &'static [u8],
    ) -> (SymbolId, Symbol) {
        let id = SymbolId::new(index);
        if name.starts_with(b"__imp_") {
            imports.push(id);
        }
        (id, Symbol::new(name))
    }

    pub fn par_iter(&self) -> impl ParallelIterator<Item = &Symbol> {
        self.symbols.par_iter().filter(|sym| sym.is_public())
    }

    // Report each new import pointer once, including names that came
    // from directives instead of symbol tables.
    pub fn take_imports(&mut self) -> impl Iterator<Item = SymbolId> + '_ {
        self.names.data_mut().iter_mut().flat_map(|imports| imports.drain(..))
    }

    pub fn add_weak_references(&mut self, files: &mut [InputFile], weak: Vec<Definition>) {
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

    pub fn gather(&mut self, bins: Vec<Bins<&mut SymbolId>>, additional: usize) {
        self.names
            .gather(&mut self.symbols, bins, additional, Self::new_global, |slot, id| *slot = id);
    }

    /// Gather reserves space for every occurrence of a global name.
    /// Once all inputs are known we only need one slot per symbol.
    pub fn finish_gather(&mut self) {
        // mimalloc copies the allocation when shrinking it to less than
        // half its size. Move large tables in parallel, preserving symbol IDs.
        let len = self.symbols.len();
        if len >= 16384 && len * 2 < self.symbols.capacity() {
            self.symbols = self.symbols.par_drain(..).collect();
        } else {
            self.symbols.shrink_to_fit();
        }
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
        // All remaining references use symbol IDs, including relocations
        // in the debug information. No one looks up a name after this.
        self.names = SymbolMap::default();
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
    fn diagnostic_names() {
        for (name, expected) in [
            ("?foo@@YAHH@Z", "int __cdecl foo(int)"),
            ("__imp_?foo@@YAHH@Z", "__declspec(dllimport) int __cdecl foo(int)"),
            ("_RNvC4demo7missing", "demo::missing"),
            ("_ZN4demo7missing17h0123456789abcdefE", "demo::missing"),
            ("_ZN4demo7missingEi", "demo::missing(int)"),
            ("__imp_f", "__imp_f"),
        ] {
            assert_eq!(Symbol::new(name.as_bytes()).to_string(), expected);
        }
    }

    #[test]
    fn gather_keeps_ids_across_input_batches() {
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
        names.find::<X86_64>(table, [x].into_iter());
        assert!(names.get(b"x").is_empty());
        assert!(!names.names.contains_key(b"y".as_slice()));
        let first = files.len();
        for _ in 0..2 {
            parse_inputs(&mut ctx, rayon::iter::once(object(*b"?x@@3HA\0", 1)));
            names.find::<X86_64>(&ctx.symbols, [x].into_iter());
            assert_eq!(names.get(b"x"), ctx.files[first].symbols);
        }
        // A new request can refer to an existing symbol.
        names.find::<X86_64>(&ctx.symbols, [y].into_iter());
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
}
