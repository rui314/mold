//! All the state of one link. Input order gives a file both its ID
//! and its priority when two equally strong symbols compete.

use std::marker::PhantomData;

use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::fatal;
use mold_common::perf::Timers;
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::delay_imports::DelayImports;
use crate::chunks::guard::GuardTables;
use crate::chunks::imports::Imports;
use crate::chunks::output_section::OutputSection;
use crate::chunks::{ChunkId, Location};
use crate::cmdline::Args;
use crate::exports::Exports;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::{InputSection, SectionId};
use crate::resources::Resources;
use crate::symbol::{MangledNames, Origin, Symbol, SymbolId, SymbolTable};

/// Symbols shared by symbol resolution, layout and the PE data directories.
/// Their IDs are stable even if a later archive supplies the definition.
pub struct SyntheticSymbols {
    pub image_base: SymbolId,
    pub enclave_config: SymbolId,
    pub tls_used: SymbolId,
    pub load_config: SymbolId,
    pub guard: [[SymbolId; 2]; 4],
    pub guard_flags: SymbolId,
    pub dll_startup: SymbolId,
    pub startup: [(SymbolId, SymbolId); 4],
}

pub struct Context<E: Target> {
    pub args: Args,
    pub files: Vec<InputFile>,
    /// Selected regular objects in input order after archive extraction
    /// and LTO. Keep the original IDs so symbol references stay valid.
    pub object_ids: Vec<FileId>,
    pub symbols: SymbolTable,
    pub syms: SyntheticSymbols,
    pub roots: Vec<SymbolId>,
    /// Pairs of __imp_f and f defined in the same image.
    pub local_imports: Vec<(SymbolId, SymbolId)>,
    pub delay_helper: Option<SymbolId>,
    pub entry: Option<SymbolId>,
    pub image_base: u64,

    // A PE section can contain many input sections and synthetic
    // chunks. The data directories refer to the individual chunks.
    pub output_sections: Vec<OutputSection>,
    chunk_locations: [Location; ChunkId::Reloc as usize + 1],
    pub headers_size: u32,
    pub file_size: u32,
    pub image_size: u32,
    pub tls_alignment: u32,
    pub pdata: Location,

    pub imports: Imports,
    pub delay_imports: DelayImports,
    pub exports: Exports,
    pub guard: GuardTables,
    pub resources: Resources,
    /// Runtime pseudo-relocation items for auto-imported data:
    /// (slot section, offset within it, __imp_ symbol).
    pub pseudo_relocs: Vec<(SectionId, u32, SymbolId)>,
    /// The __RUNTIME_PSEUDO_RELOC_LIST__[_END__] symbols, resolved
    /// before the symbol name map is released.
    pub pseudo_reloc_list: Option<SymbolId>,
    pub pseudo_reloc_list_end: Option<SymbolId>,
    /// The .ctors/.dtors contributions merged into the constructor
    /// lists (MinGW frontend), in layout order.
    pub ctor_sections: Vec<SectionId>,
    pub dtor_sections: Vec<SectionId>,
    pub ctor_list: Option<SymbolId>,
    pub dtor_list: Option<SymbolId>,
    /// Discarded COMDAT sections mapped to their kept copies:
    /// (file, original section index) -> kept section. Relocations
    /// against a section symbol in a discarded copy (GCC jump
    /// tables in .rdata reference .text$ functions this way)
    /// resolve through this map.
    pub comdat_winners: HashMap<(FileId, u32), SectionId>,
    pub relocs: Vec<u8>,

    pub timers: Timers,
    target: PhantomData<E>,
}

impl<E: Target> Context<E> {
    pub fn new(args: Args) -> Self {
        let image_base =
            args.image_base.unwrap_or(if args.dll { 0x180000000 } else { 0x140000000 });
        let mut symbols = SymbolTable::new();
        let mut sym = |name: &[u8]| symbols.intern(name);
        let syms = SyntheticSymbols {
            image_base: sym(b"__ImageBase"),
            enclave_config: sym(b"__enclave_config"),
            tls_used: sym(b"_tls_used"),
            load_config: sym(b"_load_config_used"),
            // Pointer/count pairs in the order of the guard tables.
            guard: [
                [sym(b"__guard_fids_table"), sym(b"__guard_fids_count")],
                [sym(b"__guard_iat_table"), sym(b"__guard_iat_count")],
                [sym(b"__guard_longjmp_table"), sym(b"__guard_longjmp_count")],
                [sym(b"__guard_eh_cont_table"), sym(b"__guard_eh_cont_count")],
            ],
            guard_flags: sym(b"__guard_flags"),
            dll_startup: sym(b"_DllMainCRTStartup"),
            startup: [
                (sym(b"main"), sym(b"mainCRTStartup")),
                (sym(b"wmain"), sym(b"wmainCRTStartup")),
                (sym(b"WinMain"), sym(b"WinMainCRTStartup")),
                (sym(b"wWinMain"), sym(b"wWinMainCRTStartup")),
            ],
        };
        Self {
            timers: if args.perf { Timers::new() } else { Timers::disabled() },
            args,
            files: vec![],
            object_ids: vec![],
            symbols,
            syms,
            roots: vec![],
            local_imports: vec![],
            delay_helper: None,
            entry: None,
            image_base,
            output_sections: vec![],
            chunk_locations: Default::default(),
            headers_size: 0,
            file_size: 0,
            image_size: 0,
            tls_alignment: 1,
            pdata: Location::default(),
            imports: Imports::default(),
            delay_imports: DelayImports::default(),
            exports: Exports::default(),
            guard: GuardTables::default(),
            resources: Resources::default(),
            pseudo_relocs: vec![],
            pseudo_reloc_list: None,
            pseudo_reloc_list_end: None,
            ctor_sections: vec![],
            dtor_sections: vec![],
            ctor_list: None,
            dtor_list: None,
            comdat_winners: HashMap::new(),
            relocs: vec![],
            target: PhantomData,
        }
    }

    pub fn chunk_location(&self, id: ChunkId) -> Location {
        self.chunk_locations[id as usize]
    }

    pub fn chunk_location_mut(&mut self, id: ChunkId) -> &mut Location {
        &mut self.chunk_locations[id as usize]
    }

    pub fn chunk_rva(&self, id: ChunkId) -> u32 {
        self.chunk_location(id).addr.rva
    }

    /// Starts a /time timer for a pass.
    pub fn timer(&self, name: &str) -> mold_common::perf::Timer {
        self.timers.start(name)
    }

    // Import thunks are synthesized after GC. Make their helper available
    // during archive extraction and LTO, then let the live imports decide
    // whether to keep its code.
    pub fn resolution_roots(&self) -> impl Iterator<Item = SymbolId> + '_ {
        self.roots.iter().copied().chain(self.delay_helper)
    }

    #[cfg(test)]
    pub fn push_object(&mut self, file: InputFile) {
        self.object_ids.push(FileId(self.files.len() as u32));
        self.files.push(file);
    }

    pub fn par_objects(&self) -> impl IndexedParallelIterator<Item = (FileId, &InputFile)> {
        self.object_ids.par_iter().map(|&id| (id, &self.files[id.index()]))
    }

    #[inline]
    pub fn section(&self, id: SectionId) -> &InputSection {
        id.get(&self.files)
    }

    // Archive extraction follows synthetic aliases up to the first real
    // owner. Ordinary lookups follow aliases but stop at an import slot.
    // Use Brent's cycle detection to allow long chains without allocating
    // storage or traversing any link twice in an acyclic chain.
    #[inline]
    pub fn follow_aliases(
        &self,
        mut id: SymbolId,
        mut next: impl FnMut(&Symbol) -> Option<SymbolId>,
    ) -> Option<SymbolId> {
        let mut checkpoint = id;
        let mut steps = 0usize;
        while let Some(other) = next(&self.symbols[id]) {
            if other == checkpoint {
                return None;
            }
            id = other;
            steps += 1;
            if steps.is_power_of_two() {
                checkpoint = id;
            }
        }
        Some(id)
    }

    #[inline]
    pub fn try_canonical(&self, id: SymbolId) -> Option<SymbolId> {
        self.follow_aliases(id, |sym| match sym.origin {
            Origin::Alias(target) => Some(target),
            _ => None,
        })
    }

    /// Only actual definitions participate in /entry and /export name
    /// matching. An /alternatename fallback applies to its exact spelling.
    /// A weak external has a defining object but needs a defined target.
    pub fn is_defined(&self, id: SymbolId) -> bool {
        let sym = &self.symbols[id];
        if sym.owner().is_none() && matches!(sym.origin, Origin::Alias(_)) {
            return false;
        }
        // A weak external in an unselected library member can refer
        // to a definition in another file. Check every required member.
        let mut defined = false;
        self.follow_aliases(id, |sym| {
            if sym.owner().is_some_and(|d| !self.files[d.file.index()].is_compatible::<E>()) {
                return None;
            }
            if let Origin::Alias(next) = sym.origin {
                return Some(next);
            }
            defined = sym.origin != Origin::Undefined;
            None
        });
        defined
    }

    /// A plain /entry or /export can stand for a unique C++ definition.
    /// Do not make the undecorated name an alias in the symbol table.
    /// Ordinary C references to that name still require a C definition.
    /// Keep the original ID if there is no match. A library added in
    /// the next round can still provide a definition of that name.
    pub fn resolve_undecorated(
        &self,
        names: &MangledNames,
        plain: SymbolId,
    ) -> Result<SymbolId, String> {
        let name = self.symbols[plain].name;
        if self.is_defined(plain) {
            return Ok(plain);
        }
        let mut matches = names.get(name).iter().copied().filter(|&id| self.is_defined(id));
        let Some(id) = matches.next() else { return Ok(plain) };
        if let Some(other) = matches.next() {
            return Err(format!(
                "cannot find unique match for symbol {}: {} and {}",
                display(name),
                display(self.symbols[id].name),
                display(self.symbols[other].name)
            ));
        }
        Ok(id)
    }

    #[inline]
    pub fn canonical(&self, id: SymbolId) -> SymbolId {
        self.try_canonical(id).unwrap_or_else(|| fatal!("cyclic alias for {}", self.symbols[id]))
    }

    #[inline]
    pub fn symbol_addr(&self, id: SymbolId) -> Option<Address> {
        self.symbols[self.canonical(id)].addr
    }

    #[cfg(test)]
    pub fn lookup_addr(&self, name: &[u8]) -> Option<Address> {
        self.symbols.lookup(name).and_then(|id| self.symbol_addr(id))
    }

    /// The kept copy of the section a local symbol references, if
    /// that section is a discarded COMDAT copy.
    pub fn comdat_winner(&self, file: FileId, raw: u32) -> Option<SectionId> {
        let obj = self.files[file.index()].object()?;
        let sym = obj.symbols.get(raw as usize)?;
        let sec = sym.section_number();
        if sec <= 0 {
            return None;
        }
        self.comdat_winners.get(&(file, sec as u32 - 1)).copied()
    }

    // Base relocation collection and CodeView segment references only
    // need the section number. Do not compute a local symbol's address.
    pub fn symbol_section(&self, file: FileId, raw: u32) -> Option<u16> {
        let obj = &self.files[file.index()];
        let id = obj.symbols[raw as usize];
        if id.is_global() {
            return self.symbol_addr(id).map(|addr| addr.section);
        }
        match obj.local_origin(file, raw) {
            Origin::Section(sec, _) => sec.output_section(&self.files),
            Origin::Absolute(_) => Some(0),
            _ => self.comdat_winner(file, raw).and_then(|sec| sec.output_section(&self.files)),
        }
    }

    #[inline]
    pub fn address(&self, file: FileId, raw: u32) -> Option<Address> {
        let obj = &self.files[file.index()];
        let id = obj.symbols[raw as usize];
        if id.is_global() {
            return self.symbol_addr(id);
        }
        match obj.local_origin(file, raw) {
            Origin::Section(sec, offset) => sec.addr(&self.files).map(|a| a.plus(offset)),
            Origin::Absolute(value) => Some(Address::absolute(value)),
            _ => self.comdat_winner(file, raw).and_then(|sec| {
                let sym = obj.object()?.symbols.get(raw as usize)?;
                sec.addr(&self.files).map(|a| a.plus(sym.value()))
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    #[test]
    fn undecorated_names() {
        let mut ctx = Context::<X86_64>::new(Args::default());
        let plain = ctx.symbols.intern(b"answer");
        let cpp = ctx.symbols.intern(b"?answer@@YAHH@Z");
        let alt = ctx.symbols.intern(b"fallback");
        let other = ctx.symbols.intern(b"?answer@ns@@YAHH@Z");
        let missing = ctx.symbols.intern(b"missing");
        let mut names = MangledNames::default();
        names.find(&ctx.symbols, [plain, other, cpp].into_iter());
        ctx.symbols[alt].origin = Origin::Absolute(1);
        ctx.symbols[other].origin = Origin::Alias(missing);
        assert_eq!(ctx.resolve_undecorated(&names, plain).unwrap(), plain);

        // A decorated alternate does not add an overload, even when
        // its target exists. A plain alternate is a last resort.
        ctx.symbols[other].origin = Origin::Alias(alt);
        assert_eq!(ctx.resolve_undecorated(&names, other).unwrap(), other);
        assert_eq!(ctx.resolve_undecorated(&names, plain).unwrap(), plain);
        ctx.symbols[plain].origin = Origin::Alias(alt);
        assert_eq!(ctx.resolve_undecorated(&names, plain).unwrap(), plain);
        ctx.symbols[cpp].origin = Origin::Absolute(2);
        assert_eq!(ctx.resolve_undecorated(&names, plain).unwrap(), cpp);

        // A later library can introduce an overload whose name sorts
        // first. The diagnostic must not depend on symbol ID allocation.
        let overload = ctx.symbols.intern(b"?answer@@YAHF@Z");
        ctx.symbols[overload].origin = Origin::Absolute(4);
        names.find(&ctx.symbols, [plain].into_iter());
        assert_eq!(
            ctx.resolve_undecorated(&names, plain).unwrap_err(),
            "cannot find unique match for symbol answer: ?answer@@YAHF@Z and ?answer@@YAHH@Z"
        );

        ctx.symbols[plain].origin = Origin::Absolute(3);
        assert_eq!(ctx.resolve_undecorated(&names, plain).unwrap(), plain);
        assert_eq!(ctx.resolve_undecorated(&names, cpp).unwrap(), cpp);
    }
}
