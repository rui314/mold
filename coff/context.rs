//! All the state of one link. Input order gives a file both its ID
//! and its priority when two equally strong symbols compete.

use std::marker::PhantomData;

use mold_common::bytes::display;
use mold_common::fatal;
use mold_common::perf::Timers;

use crate::arch::{Address, Target};
use crate::cmdline::Args;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::{InputSection, SectionId};
use crate::symbol::{Origin, SymbolId, SymbolTable};

pub struct Context<E: Target> {
    pub args: Args,
    pub files: Vec<InputFile>,
    pub symbols: SymbolTable,
    pub roots: Vec<SymbolId>,
    pub delay_helper: Option<SymbolId>,
    pub entry: Option<SymbolId>,
    pub image_base: u64,
    pub timers: Timers,
    target: PhantomData<E>,
}

impl<E: Target> Context<E> {
    pub fn new(args: Args) -> Self {
        let image_base =
            args.image_base.unwrap_or(if args.dll { 0x180000000 } else { 0x140000000 });
        Self {
            timers: if args.perf { Timers::new() } else { Timers::disabled() },
            args,
            files: vec![],
            symbols: SymbolTable::new(),
            roots: vec![],
            delay_helper: None,
            entry: None,
            image_base,
            target: PhantomData,
        }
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

    #[inline]
    pub fn section(&self, id: SectionId) -> &InputSection {
        &self.files[id.file.index()].sections[id.index as usize]
    }

    #[inline]
    pub fn section_mut(&mut self, id: SectionId) -> &mut InputSection {
        &mut self.files[id.file.index()].sections[id.index as usize]
    }

    #[inline]
    pub fn try_canonical(&self, mut id: SymbolId) -> Option<SymbolId> {
        let mut n = 0;
        while let Origin::Alias(other) = self.symbols[id].origin {
            id = other;
            n += 1;
            if n > 256 {
                return None;
            }
        }
        Some(id)
    }

    #[inline]
    pub fn canonical(&self, id: SymbolId) -> SymbolId {
        self.try_canonical(id).unwrap_or_else(|| {
            fatal!("cyclic or too long symbol alias chain for {}", display(self.symbols[id].name))
        })
    }

    #[inline]
    pub fn origin(&self, file: FileId, raw: u32) -> Origin {
        let obj = &self.files[file.index()];
        let id = obj.symbols[raw as usize];
        if id.is_global() {
            self.symbols[self.canonical(id)].origin
        } else {
            obj.local_origin(file, raw)
        }
    }

    #[inline]
    pub fn symbol_addr(&self, id: SymbolId) -> Option<Address> {
        self.symbols[self.canonical(id)].addr
    }

    pub fn lookup_addr(&self, name: &[u8]) -> Option<Address> {
        self.symbols.lookup(name).and_then(|id| self.symbol_addr(id))
    }

    #[inline]
    pub fn address(&self, file: FileId, raw: u32) -> Option<Address> {
        let obj = &self.files[file.index()];
        let id = obj.symbols[raw as usize];
        if id.is_global() {
            return self.symbol_addr(id);
        }
        match obj.local_origin(file, raw) {
            Origin::Section(sec, offset) => self.section(sec).addr().map(|a| a.plus(offset)),
            Origin::Absolute(value) => Some(Address::absolute(value)),
            _ => None,
        }
    }
}
