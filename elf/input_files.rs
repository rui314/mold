//! Input object files and shared libraries.

// DWARF constants keep the spelling of the specification.
#![allow(non_upper_case_globals)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ops::{Index, IndexMut, Range};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};

use mold_common::bits::{align_to, bits};
use mold_common::bytes::{cstr_at, display};
use mold_common::leb128::{read_sleb, read_uleb};
use mold_common::mapped_file::MappedFile;
use mold_common::mem::leak_bytes;
use mold_common::parallel::SyncUnsafeCell;
use mold_common::path::path_clean;
use mold_common::perf::Counter;
use mold_common::symbol_map::Bins;
use mold_common::{error, fatal, out, warn};
use rayon::prelude::*;

use crate::arch::{Family, Target};
use crate::chunks::merged::{MergedSection, MergedSectionCache};
use crate::cmdline::Args;
use crate::context::Context;
use crate::elf::*;
use crate::input_sections::{
    CieRecord, FdeRecord, FragmentRef, InputSection, InputSectionId, MergeInfo, SFrameFde,
    SectionList,
};
use crate::symbol::{
    NEEDS_CANONICAL, NEEDS_PLT, Origin, OriginValue, ParallelSymbolAllocator, Symbol, SymbolEditor,
    SymbolId, SymbolSlot, SymbolTable,
};
use bstr::BStr;

// Store short name lengths exactly. For a long name, store a logarithmic lower
// bound so that finding its exact length requires scanning only its suffix.
#[derive(Clone, Copy, Debug, Default)]
struct NameLen(u8);

impl NameLen {
    const LONG_NAME: usize = 240;

    #[inline]
    fn new(len: usize) -> Self {
        if len < Self::LONG_NAME {
            return Self(len as u8);
        }
        let log2 = (len - Self::LONG_NAME + 1).ilog2() as usize;
        Self((Self::LONG_NAME + log2.min(u8::MAX as usize - Self::LONG_NAME)) as u8)
    }

    #[inline]
    fn is_long(self) -> bool {
        self.0 as usize >= Self::LONG_NAME
    }

    #[inline]
    fn lower_bound(self) -> usize {
        if !self.is_long() {
            return self.0 as usize;
        }
        Self::LONG_NAME - 1 + (1 << (self.0 as usize - Self::LONG_NAME))
    }

    #[inline]
    fn get(self, strtab: &'static [u8], offset: usize) -> &'static [u8] {
        let rest = strtab.get(offset..).unwrap_or(&[]);
        let lower = self.lower_bound().min(rest.len());
        let len = if self.is_long() { lower + cstr_at(rest, lower).len() } else { lower };
        &rest[..len]
    }
}

/// Index of an object file in `Context::objs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjId(pub u32);

/// Index of a shared library in `Context::dsos`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DsoId(pub u32);

/// A dummy symbol awaiting its slot in the central symbol vector. It replaces
/// a section symbol in a relocation and points to a section fragment or to
/// an offset in an input section. See redirect_section_relocations().
/// Keep only the varying fields here so that growing file-local vectors does
/// not repeatedly copy full Symbols.
pub struct DummySymbol {
    origin: Origin,
    value: u64,
    sym_idx: u32,
}

impl DummySymbol {
    #[inline]
    pub(crate) fn into_symbol<E: Target>(self, file: &ObjectFile<E>) -> Symbol {
        let esym = &file.base.elf_syms[self.sym_idx as usize];
        let mut sym = match self.origin.get() {
            OriginValue::Fragment(fragment) => {
                let mut sym = Symbol::new(BStr::new(b"<fragment>"));
                sym.set_fragment_dummy(true);
                sym.set_fragment(fragment);
                sym
            }
            OriginValue::InputSection(section) => {
                // Name it after the section, as the section symbol is named.
                let shndx = file.shndx_from(self.sym_idx as usize, esym.st_shndx());
                let mut sym = Symbol::new(BStr::new(file.section(shndx).unwrap().name(file)));
                sym.set_input_section(section);
                sym
            }
            _ => unreachable!(),
        };
        sym.set_file(FileId::Obj(file.id()));
        sym.set_sym_idx(self.sym_idx);
        sym.set_esym(esym);
        sym.set_visibility(STV_HIDDEN);
        sym.value = self.value;
        sym
    }
}

impl ObjId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl DsoId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// Owns all files in stable storage and keeps the live files' pool indices
/// separately. This is the Rust equivalent of C++ mold's `obj_pool` /
/// `dso_pool` and `objs` / `dsos` vectors.
pub struct FileList<T: FileInPool> {
    pool: Vec<Box<T>>,
    // Indices are unique and increasing: push appends, and retain preserves
    // order. Mutable iterators can therefore split the pool into disjoint
    // slices as they visit live files.
    live: Vec<u32>,
}

/// Supplies the stable pool index stored in each input file.
pub trait FileInPool {
    fn set_file_index(&mut self, index: u32);
}

impl<T: FileInPool> Default for FileList<T> {
    fn default() -> Self {
        Self { pool: Vec::new(), live: Vec::new() }
    }
}

impl<T: FileInPool> FileList<T> {
    /// Adds a file to the stable pool and the live index vector, returning its
    /// stable pool index.
    pub fn push(&mut self, mut file: Box<T>) -> u32 {
        let index = u32::try_from(self.pool.len()).expect("too many input files");
        // Packed input-section IDs reserve two of the file-index bits.
        assert!(index < 1 << 30, "too many input files");
        file.set_file_index(index);
        self.pool.push(file);
        self.live.push(index);
        index
    }

    pub fn len(&self) -> usize {
        self.live.len()
    }

    pub fn pool_len(&self) -> usize {
        self.pool.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    pub fn first(&self) -> Option<&T> {
        self.live.first().map(|&index| self.pool[index as usize].as_ref())
    }

    /// Returns the nth live file; stable pool indices may contain holes.
    pub(crate) fn live_file(&self, index: usize) -> &T {
        &self.pool[self.live[index] as usize]
    }

    pub fn iter(&self) -> FileIter<'_, T> {
        FileIter { pool: &self.pool, live: self.live.iter() }
    }

    pub fn iter_mut(&mut self) -> FileIterMut<'_, T> {
        FileIterMut { pool: &mut self.pool, live: &self.live, offset: 0 }
    }

    /// Iterates over the pool, including files erased from the live vector.
    pub fn pool_iter(&self) -> impl ExactSizeIterator<Item = &T> + DoubleEndedIterator {
        self.pool.iter().map(Box::as_ref)
    }

    pub fn par_iter(&self) -> impl IndexedParallelIterator<Item = &T>
    where
        T: Sync,
    {
        self.live.par_iter().map(|&index| self.pool[index as usize].as_ref())
    }

    pub fn par_iter_mut(&mut self) -> impl IndexedParallelIterator<Item = &mut T>
    where
        T: Send,
    {
        // Preserve indexed live-file order using Rayon's standard producer.
        self.iter_mut().collect::<Vec<_>>().into_par_iter()
    }

    /// Erases indices from the live vector without destroying their
    /// pool-owned files.
    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        self.live.retain(|&index| keep(&self.pool[index as usize]));
    }
}

impl<T: FileInPool> Index<usize> for FileList<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        &self.pool[index]
    }
}

impl<T: FileInPool> IndexMut<usize> for FileList<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        &mut self.pool[index]
    }
}

impl<'a, T: FileInPool> IntoIterator for &'a FileList<T> {
    type Item = &'a T;
    type IntoIter = FileIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T: FileInPool> IntoIterator for &'a mut FileList<T> {
    type Item = &'a mut T;
    type IntoIter = FileIterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<T: FileInPool> IntoIterator for FileList<T> {
    type Item = Box<T>;
    type IntoIter = std::vec::IntoIter<Box<T>>;

    fn into_iter(self) -> Self::IntoIter {
        debug_assert_eq!(self.live.len(), self.pool.len());
        self.pool.into_iter()
    }
}

/// Iterates over live files by their stable pool indices.
pub struct FileIter<'a, T> {
    pool: &'a [Box<T>],
    live: std::slice::Iter<'a, u32>,
}

impl<'a, T> Iterator for FileIter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<&'a T> {
        self.live.next().map(|&index| self.pool[index as usize].as_ref())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.live.size_hint()
    }
}

impl<'a, T> DoubleEndedIterator for FileIter<'a, T> {
    fn next_back(&mut self) -> Option<&'a T> {
        self.live.next_back().map(|&index| self.pool[index as usize].as_ref())
    }
}

impl<T> ExactSizeIterator for FileIter<'_, T> {}
impl<T> std::iter::FusedIterator for FileIter<'_, T> {}

/// Iterates mutably over live files, removing each visited slot from the
/// remaining pool slice so that returned references cannot overlap.
pub struct FileIterMut<'a, T> {
    pool: &'a mut [Box<T>],
    live: &'a [u32],
    // The stable index corresponding to pool[0].
    offset: usize,
}

impl<'a, T> Iterator for FileIterMut<'a, T> {
    type Item = &'a mut T;

    fn next(&mut self) -> Option<&'a mut T> {
        let (&index, live) = self.live.split_first()?;
        self.live = live;
        let (_, pool) = std::mem::take(&mut self.pool).split_at_mut(index as usize - self.offset);
        let (file, pool) = pool.split_first_mut().unwrap();
        self.pool = pool;
        self.offset = index as usize + 1;
        Some(file.as_mut())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.live.len(), Some(self.live.len()))
    }
}

impl<'a, T> DoubleEndedIterator for FileIterMut<'a, T> {
    fn next_back(&mut self) -> Option<&'a mut T> {
        let (&index, live) = self.live.split_last()?;
        self.live = live;
        let (pool, tail) =
            std::mem::take(&mut self.pool).split_at_mut(index as usize - self.offset);
        self.pool = pool;
        Some(tail[0].as_mut())
    }
}

impl<T> ExactSizeIterator for FileIterMut<'_, T> {}
impl<T> std::iter::FusedIterator for FileIterMut<'_, T> {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FileId {
    Obj(ObjId),
    Dso(DsoId),
}

impl FileId {
    pub fn is_dso(self) -> bool {
        matches!(self, Self::Dso(_))
    }
}

impl From<ObjId> for FileId {
    fn from(id: ObjId) -> Self {
        Self::Obj(id)
    }
}

impl From<DsoId> for FileId {
    fn from(id: DsoId) -> Self {
        Self::Dso(id)
    }
}

// InputFile contains the fields shared by ObjectFile and SharedFile.
#[derive(Debug)]
pub struct InputFile<E: Target> {
    pub mf: Option<&'static MappedFile>,
    pub filename: Cow<'static, str>,

    /// Position in the command line; lower is earlier. Symbol resolution
    /// breaks ties in favor of earlier files.
    pub priority: u32,
    file_index: u32,
    /// Files explicitly included in the output are reachable from creation.
    /// Archive members and --as-needed DSOs become reachable when referenced.
    /// Resolution ranks unreachable definitions lower, so this must be set
    /// before the first symbol resolution pass.
    pub is_reachable: AtomicBool,
    pub is_little_endian: bool,
    pub e_flags: u32,

    pub shdrs: &'static [ElfShdr<E>],
    pub shstrtab: &'static [u8],
    pub elf_syms: Cow<'static, [ElfSym<E>]>,
    pub symbol_strtab: &'static [u8],

    // Parallel to elf_syms; avoids rescanning complete symbol names.
    symbol_name_lengths: Vec<NameLen>,

    /// The symbol for each entry of `elf_syms`, plus any fragment dummies
    /// appended after them.
    pub symbols: Vec<SymbolId>,
    pub first_global: usize,

    pub as_needed: bool,

    // To create an output .symtab
    pub local_symtab_idx: u32,
    pub global_symtab_idx: u32,
    pub num_local_symtab: u32,
    pub num_global_symtab: u32,
    pub strtab_offset: u64,
    pub strtab_size: u64,

    // Output symbol table index (relative to the file's block) of each
    // symbol, or -1 if not written.
    pub output_sym_indices: Vec<i32>,
}

impl<E: Target> InputFile<E> {
    fn empty(filename: Cow<'static, str>) -> Self {
        Self {
            mf: None,
            filename,
            priority: 0,
            file_index: u32::MAX,
            is_reachable: AtomicBool::new(false),
            is_little_endian: true,
            e_flags: 0,
            shdrs: &[],
            shstrtab: &[],
            elf_syms: Cow::Borrowed(&[]),
            symbol_strtab: &[],
            symbol_name_lengths: Vec::new(),
            symbols: Vec::new(),
            first_global: 0,
            as_needed: false,
            local_symtab_idx: 0,
            global_symtab_idx: 0,
            num_local_symtab: 0,
            num_global_symtab: 0,
            strtab_offset: 0,
            strtab_size: 0,
            output_sym_indices: Vec::new(),
        }
    }

    /// Reads the ELF and section headers.
    fn parse(mf: &'static MappedFile, display: &dyn fmt::Display) -> Self {
        let data = mf.data();
        if data.len() < size_of::<ElfEhdr<E>>() {
            fatal!("{display}: file too small");
        }
        if !data.starts_with(b"\x7fELF") {
            fatal!("{display}: not an ELF file");
        }

        let ehdr = record_from_bytes::<ElfEhdr<E>>(data);
        let shoff = ehdr.e_shoff.get() as usize;
        let shdr_size = size_of::<ElfShdr<E>>();

        // e_shnum contains the total number of sections in an object file.
        // Since it is a 16-bit integer field, it's not large enough to
        // represent >65535 sections. If an object file contains more than
        // 65279 sections, e_shnum is zero and the actual number is stored in
        // the first section header's sh_size field.
        let first = data.get(shoff..shoff + shdr_size).map(record_from_bytes::<ElfShdr<E>>);
        let num_sections = match (ehdr.e_shnum.get(), first) {
            (0, Some(first)) => first.sh_size.get() as usize,
            (n, _) => n as usize,
        };

        let Some(shdr_bytes) = data.get(shoff..shoff + num_sections * shdr_size) else {
            fatal!(
                "{}: e_shoff or e_shnum corrupted: {} {num_sections}",
                mf.name.display(),
                data.len()
            );
        };
        let shdrs = records_from_bytes::<ElfShdr<E>>(shdr_bytes);

        let mut file = Self {
            mf: Some(mf),
            is_little_endian: E::IS_LITTLE,
            e_flags: ehdr.e_flags.get(),
            shdrs,
            ..Self::empty(mf.name.to_string_lossy())
        };

        // e_shstrndx is a 16-bit field. If .shstrtab's section index is too
        // large, the actual index is stored in the first section header's
        // sh_link field.
        let shstrtab_idx = if u32::from(ehdr.e_shstrndx.get()) == SHN_XINDEX {
            file.shdrs.first().map_or(0, |s| s.sh_link.get() as usize)
        } else {
            ehdr.e_shstrndx.get() as usize
        };
        file.shstrtab = file.section_contents_checked(shstrtab_idx, display);
        file
    }

    #[inline]
    pub fn is_reachable(&self) -> bool {
        self.is_reachable.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_reachable(&self, value: bool) {
        self.is_reachable.store(value, Ordering::Relaxed);
    }

    /// Marks the file reachable, returning true if it wasn't already.
    #[inline]
    pub fn mark_reachable(&self) -> bool {
        // A relaxed load + branch (assuming miss) takes only around 20 cycles,
        // while an atomic RMW can easily take hundreds on x86. Often another
        // thread has already marked the file, so test optimistically first.
        if self.is_reachable.load(Ordering::Relaxed) {
            return false;
        }
        !self.is_reachable.swap(true, Ordering::Relaxed)
    }

    #[inline]
    pub fn data(&self) -> &'static [u8] {
        self.mf.map_or(&[], MappedFile::data)
    }

    /// The contents of a section, checked against the file size.
    #[inline]
    pub fn section_contents(&self, idx: usize) -> &'static [u8] {
        self.section_contents_checked(idx, &self.filename)
    }

    fn section_contents_checked(&self, idx: usize, display: &dyn fmt::Display) -> &'static [u8] {
        if idx >= self.shdrs.len() {
            fatal!("{display}: invalid section index: {idx}");
        }
        &self.data()[self.section_range_checked(&self.shdrs[idx], display)]
    }

    /// The contents described by a section header.
    #[inline]
    pub(crate) fn section_contents_from_shdr(&self, shdr: &ElfShdr<E>) -> &'static [u8] {
        &self.data()[self.section_range(shdr)]
    }

    /// The file range described by a section header, checked against the
    /// file size.
    pub(crate) fn section_range(&self, shdr: &ElfShdr<E>) -> Range<usize> {
        self.section_range_checked(shdr, &self.filename)
    }

    fn section_range_checked(&self, shdr: &ElfShdr<E>, display: &dyn fmt::Display) -> Range<usize> {
        let (sh_offset, sh_size) = (shdr.sh_offset.get(), shdr.sh_size.get());
        let start = sh_offset as usize;
        let end = start.saturating_add(sh_size as usize);
        if end > self.data().len() {
            fatal!("{display}: section header is out of range: {sh_offset}");
        }
        start..end
    }

    pub fn find_section(&self, sh_type: u32) -> Option<usize> {
        self.shdrs.iter().position(|shdr| shdr.sh_type.get() == sh_type)
    }

    #[inline]
    pub fn section_name(&self, shndx: usize) -> &'static [u8] {
        cstr_at(self.shstrtab, self.shdrs[shndx].sh_name.get() as usize)
    }

    /// Returns a symbol name using the precomputed length when available.
    #[inline(always)]
    pub fn symbol_name_in(&self, i: usize) -> &'static [u8] {
        let offset = self.elf_syms[i].st_name() as usize;
        if let Some(len) = self.symbol_name_lengths.get(i) {
            len.get(self.symbol_strtab, offset)
        } else {
            cstr_at(self.symbol_strtab, offset)
        }
    }

    pub fn global_symbols(&self) -> &[SymbolId] {
        &self.symbols[self.first_global.min(self.symbols.len())..]
    }

    pub fn local_symbols(&self) -> &[SymbolId] {
        &self.symbols[..self.first_global.min(self.symbols.len())]
    }

    // Find the source filename. It should be listed in symtab as STT_FILE.
    pub fn source_name(&self, symbols: &SymbolTable) -> Option<&'static [u8]> {
        self.local_symbols().iter().map(|&id| &symbols[id]).find(|sym| sym.ty() == STT_FILE).map(
            |sym| {
                let name: &'static BStr = sym.name();
                &**name
            },
        )
    }
}

// A COMDAT group usually contains an inline function's code and related data,
// such as its string literals. Groups are identified by a signature. If two
// groups have the same signature, the linker keeps one and discards the
// sections in the other.
#[derive(Debug)]
pub struct ComdatGroupRef {
    pub sect_idx: u32,

    // Signatures are assigned before the high bit records ownership.
    signature_and_owner: SymbolId,
}

impl ComdatGroupRef {
    const IS_OWNER: u32 = 1 << 31;

    fn new(sect_idx: u32, signature: SymbolId) -> Self {
        assert!(signature.0 < Self::IS_OWNER);
        Self { sect_idx, signature_and_owner: signature }
    }

    #[inline]
    pub fn signature(&self) -> SymbolId {
        SymbolId(self.signature_and_owner.0 & !Self::IS_OWNER)
    }

    #[inline]
    pub fn is_owner(&self) -> bool {
        self.signature_and_owner.0 & Self::IS_OWNER != 0
    }

    #[inline]
    pub fn set_owner(&mut self, is_owner: bool) {
        let word = &mut self.signature_and_owner.0;
        if is_owner {
            *word |= Self::IS_OWNER;
        } else {
            *word &= !Self::IS_OWNER;
        }
    }

    /// Check that a newly interned signature fits before using the high bit
    /// for ownership. Ordinary signatures are checked by new().
    #[inline]
    pub(crate) fn new_signature(&self) -> SymbolId {
        assert!(!self.is_owner(), "too many symbols for COMDAT signature");
        self.signature_and_owner
    }
}

const _: () = assert!(size_of::<ComdatGroupRef>() == 8);

/// RISC-V attributes read from `.riscv.attributes`.
#[derive(Debug, Default)]
pub struct RiscvAttributes {
    pub stack_align: Option<u64>,
    pub arch: Option<&'static [u8]>,
    pub unaligned_access: bool,
}

/// An ordinary relocation table decoded from CREL.
///
/// Allocated input sections rewrite relocation types while their output bytes
/// are copied. Each relocation section belongs to exactly one input section,
/// so those writes are disjoint even though the files themselves are shared
/// by the parallel copy tasks.
struct DecodedRelocations<R> {
    records: SyncUnsafeCell<Box<[R]>>,
}

impl<R> DecodedRelocations<R> {
    fn new(records: Box<[R]>) -> Self {
        Self { records: SyncUnsafeCell::new(records) }
    }

    fn as_slice(&self) -> &[R] {
        // SAFETY: mutable access is restricted to exclusive linker phases and
        // disjoint relocation sections.
        unsafe { &*self.records.get() }
    }

    fn as_mut_slice(&mut self) -> &mut [R] {
        self.records.get_mut()
    }

    /// Gives `f` mutable access through a shared file reference.
    ///
    /// # Safety
    ///
    /// The caller must exclusively own this relocation table until `f`
    /// returns.
    unsafe fn with_mut_slice(&self, f: impl FnOnce(&mut [R])) {
        // SAFETY: the caller upholds the exclusive-access requirement.
        f(unsafe { &mut *self.records.get() });
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl<R: fmt::Debug> fmt::Debug for DecodedRelocations<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DecodedRelocations").field(&self.as_slice()).finish()
    }
}

/// Whether an object is native code, plugin input, or plugin output.
#[derive(Clone, Copy, Debug)]
pub enum ObjectOrigin {
    Regular,
    LtoInput(&'static mold_common::plugin::Input),
    LtoOutput,
}

// ObjectFile represents an input .o file.
#[derive(Debug)]
pub struct ObjectFile<E: Target> {
    pub base: InputFile<E>,
    pub archive_name: &'static Path,

    /// The sections by section header index, plus sections synthesized
    /// for common symbols.
    pub sections: SectionList<E>,
    pub sections_parsed: bool,

    pub elf_sections2: Vec<ElfShdr<E>>,

    /// CREL relocation tables decoded into ordinary records, indexed by
    /// relocation section. Records remain in the target's file layout.
    decoded_crel: Vec<Option<DecodedRelocations<ElfRel<E>>>>,

    /// The number of section headers in the file.
    pub num_elf_sections: usize,

    pub cies: Vec<CieRecord>,
    pub fdes: Vec<FdeRecord>,
    pub has_symver: Vec<bool>,
    pub comdat_groups: Vec<ComdatGroupRef>,
    pub comdat_discarded: Vec<bool>,

    /// The section indices of SHT_GROUP sections whose flag word is 0.
    /// Such a group only ties its members together so that they are kept
    /// or discarded as a unit; unlike a COMDAT group, it is never
    /// deduplicated. Only -r output, which preserves groups, uses them.
    pub non_comdat_groups: Vec<u32>,

    /// The section indices of the COMDAT groups GCC emits for .debug_macro.
    /// We don't deduplicate them (see read_section_metadata), so they are
    /// handled like `non_comdat_groups`, except that they are COMDAT groups
    /// in -r output.
    pub debug_macro_groups: Vec<u32>,

    pub eh_frame_sections: Vec<u32>,
    pub sframe_sections: Vec<u32>,
    pub sframe_fdes: Vec<SFrameFde>,

    pub exclude_libs: bool,
    pub gnu_properties: BTreeMap<u32, u32>,
    pub needs_executable_stack: bool,
    pub origin: ObjectOrigin,
    pub is_gcc_offload_obj: bool,
    pub is_rust_obj: bool,
    pub is_dwarf32: bool,
    pub has_init_array: bool,
    pub has_ctors: bool,

    // Output .eh_frame layout
    pub fde_offset: u64,
    pub fde_size: u64,

    // The contents of .llvm_addrsig, for ICF
    pub llvm_addrsig: Option<&'static [u8]>,

    // .debug_info sections
    pub debug_info_sections: Vec<u32>,
    // For .gdb_index
    pub debug_pubnames: Option<u32>,
    pub debug_pubtypes: Option<u32>,

    // For LTO
    /// COMDAT group signatures of the symbols of an IR object, by symbol
    /// index. IR objects have no sections, so their COMDAT groups are
    /// tracked per symbol.
    lto_comdat_keys: Vec<Option<&'static [u8]>>,
    pub lto_comdat_signatures: Vec<Option<SymbolId>>,
    pub lto_comdat_discarded: Vec<bool>,

    // Target-specific members
    /// Section index of .gnu.attributes.
    pub gnu_attributes: Option<u32>,
    pub arm_vfp_args: Option<u8>,
    pub riscv_attributes: RiscvAttributes,
    /// `.got2` for PPC32.
    pub got2: Option<u32>,

    symtab_shndx: &'static [[u8; 4]],
    num_common_symbols: u32,
}

impl<E: Target> fmt::Display for ObjectFile<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        display_file(&self.base.filename, self.archive_name).fmt(f)
    }
}

impl<E: Target> FileInPool for ObjectFile<E> {
    fn set_file_index(&mut self, index: u32) {
        self.base.file_index = index;
    }
}

impl<E: Target> ObjectFile<E> {
    #[inline]
    pub fn is_lto_input(&self) -> bool {
        matches!(self.origin, ObjectOrigin::LtoInput(_))
    }

    /// The section header at `shndx`, including headers synthesized for
    /// common symbols.
    #[inline]
    pub fn shdr(&self, shndx: usize) -> &ElfShdr<E> {
        if shndx < self.num_elf_sections {
            &self.base.shdrs[shndx]
        } else {
            &self.elf_sections2[shndx - self.num_elf_sections]
        }
    }

    /// Returns a relocation table as an array. A CREL table must have been
    /// decoded into the side table, which isn't done up front for
    /// non-allocated sections unless -r or --emit-relocs is given. Use
    /// relocation_iter() to read relocations of any section.
    #[inline(always)]
    pub(crate) fn relocations(&self, relsec_idx: Option<u32>) -> &[ElfRel<E>] {
        let Some(relsec_idx) = relsec_idx else {
            return &[];
        };
        if let Some(Some(rels)) = self.decoded_crel.get(relsec_idx as usize) {
            return rels.as_slice();
        }

        rels_from_bytes::<E>(self.input_relocation_data(relsec_idx))
    }

    #[inline(always)]
    fn input_relocation_data(&self, relsec_idx: u32) -> &[u8] {
        self.base.section_contents_from_shdr(&self.base.shdrs[relsec_idx as usize])
    }
}

/// Formats a file the way it appears in diagnostics before the file
/// object exists.
pub fn display_file<'a>(filename: &'a str, archive_name: &'a Path) -> impl fmt::Display + 'a {
    fmt::from_fn(move |f| {
        if archive_name.as_os_str().is_empty() {
            write!(f, "{}", path_clean(filename))
        } else {
            write!(f, "{}({})", mold_common::path::clean_path(archive_name).display(), filename)
        }
    })
}

fn is_debug_section<E: Target>(shdr: &ElfShdr<E>, name: &[u8]) -> bool {
    shdr.sh_flags.get() & SHF_ALLOC as u64 == 0 && name.starts_with(b".debug_")
}

/// Read file attributes for a given vendor from .ARM.attributes or .gnu.attributes.
pub fn parse_attributes<E: Target>(
    data: &'static [u8],
    vendor: &[u8],
    mut add: impl FnMut(u64, u64, &'static [u8]),
) -> Option<()> {
    fn uleb(p: &mut &[u8]) -> Option<u64> {
        p.iter().any(|b| b & 0x80 == 0).then(|| read_uleb(p))
    }

    let mut data = data.strip_prefix(b"A")?;
    while !data.is_empty() {
        // Older versions of mold concatenated entire .gnu.attributes
        // sections, repeating the format byte before each vendor record.
        if data.starts_with(b"A") && data.get(5..9) == Some(b"gnu\0") {
            data = &data[1..];
        }

        let size = E::read_u32(data.get(..4)?) as usize;
        let record = data.get(4..size)?;
        data = &data[size..];
        let Some(mut sub) = record.strip_prefix(vendor) else { continue };
        while !sub.is_empty() {
            let kind = sub[0];
            let size = E::read_u32(sub.get(1..5)?) as usize;
            let mut p = sub.get(5..size)?;
            sub = &sub[size..];
            if kind != ELF_TAG_FILE as u8 {
                continue;
            }
            while !p.is_empty() {
                let tag = uleb(&mut p)?;

                // Even tags have an integer and odd tags a string, except
                // for ARM tags below 32. Tag_compatibility (32) has both.
                let string = if vendor == b"aeabi\0" && tag < 32 {
                    matches!(tag, 4 | 5)
                } else {
                    tag % 2 == 1
                };
                let val = if string { 0 } else { uleb(&mut p)? };
                let mut s: &[u8] = &[];
                if string || tag == 32 {
                    (s, p) = p.split_at(p.iter().position(|&b| b == 0)? + 1);
                }
                add(tag, val, s);
            }
        }
    }
    Some(())
}

/// The type and the value of each property in the contents of a
/// .note.gnu.property section. Only properties with 32-bit values, which
/// most of the defined ones have, are returned. Others such as
/// GNU_PROPERTY_STACK_SIZE and GNU_PROPERTY_NO_COPY_ON_PROTECTED are skipped.
fn gnu_properties<E: Target>(mut data: &[u8]) -> impl Iterator<Item = (u32, u32)> + '_ {
    // The descriptors of the GNU property notes
    let descs = std::iter::from_fn(move || {
        while data.len() >= size_of::<ElfNhdr<E>>() {
            let hdr = ElfNhdr::<E>::parse(data);
            data = &data[size_of::<ElfNhdr<E>>()..];

            let name_len = hdr.n_namesz.get() as usize;
            let name = &data[..name_len.saturating_sub(1).min(data.len())];
            data = &data[(align_to(name_len as u64, 4) as usize).min(data.len())..];

            let desc_len = hdr.n_descsz.get() as usize;
            let desc = &data[..desc_len.min(data.len())];
            data =
                &data[(align_to(desc_len as u64, E::WORD_SIZE as u64) as usize).min(data.len())..];

            if hdr.n_type.get() == NT_GNU_PROPERTY_TYPE_0 && name == b"GNU" {
                return Some(desc);
            }
        }
        None
    });

    descs.flat_map(|mut desc| {
        std::iter::from_fn(move || {
            while desc.len() >= 8 {
                let ty = E::read_u32(desc);
                let size = E::read_u32(&desc[4..]) as usize;
                desc = &desc[8..];
                let val = desc.get(..4).map(E::read_u32);
                desc =
                    &desc[(align_to(size as u64, E::WORD_SIZE as u64) as usize).min(desc.len())..];
                if size == 4
                    && let Some(val) = val
                {
                    return Some((ty, val));
                }
            }
            None
        })
    })
}

fn is_known_section_type<E: Target>(shdr: &ElfShdr<E>) -> bool {
    let ty = shdr.sh_type.get();
    let flags = shdr.sh_flags.get() as u32;
    if matches!(
        ty,
        SHT_PROGBITS | SHT_NOTE | SHT_NOBITS | SHT_INIT_ARRAY | SHT_FINI_ARRAY | SHT_PREINIT_ARRAY
    ) {
        return true;
    }
    if (SHT_LOUSER..=SHT_HIUSER).contains(&ty) && flags & SHF_ALLOC == 0 {
        return true;
    }
    if (SHT_LOOS..=SHT_HIOS).contains(&ty) && flags & SHF_OS_NONCONFORMING == 0 {
        return true;
    }
    match E::FAMILY {
        Family::X86_64 if ty == SHT_X86_64_UNWIND => true,
        Family::Arm32 if ty == SHT_ARM_EXIDX || ty == SHT_ARM_ATTRIBUTES => true,
        Family::RiscV if ty == SHT_RISCV_ATTRIBUTES => true,
        Family::Mips if ty == SHT_MIPS_DWARF => true,
        _ => false,
    }
}

// Decode CREL entries one at a time so callers can either stream them or
// materialize them in an array.
struct CrelReader<'a, E: Target> {
    data: &'a [u8],
    remaining: usize,
    scale: u32,
    is_rela: bool,
    offset: u64,
    r_type: i64,
    r_sym: i64,
    addend: i64,
    target: PhantomData<E>,
}

impl<'a, E: Target> CrelReader<'a, E> {
    fn new(file: &dyn fmt::Display, mut data: &'a [u8]) -> Self {
        let hdr = read_uleb(&mut data);
        let is_rela = hdr & 0b100 != 0;
        if is_rela && !E::IS_RELA {
            fatal!("{file}: CREL with addends is not supported for {}", E::NAME);
        }
        CrelReader {
            data,
            remaining: (hdr >> 3) as usize,
            scale: (hdr & 0b11) as u32,
            is_rela,
            offset: 0,
            r_type: 0,
            r_sym: 0,
            addend: 0,
            target: PhantomData,
        }
    }
}

/// Reads only the relocation count from a CREL header. Invalid input is left
/// for the ordinary decoder to diagnose if the section is later selected.
fn crel_count(data: &[u8]) -> Option<usize> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(10).enumerate() {
        let payload = u64::from(byte & 0x7f);
        let shift = i * 7;
        if shift == 63 && payload > 1 {
            return None;
        }
        value |= payload << shift;
        if byte & 0x80 == 0 {
            return usize::try_from(value >> 3).ok();
        }
    }
    None
}

impl<E: Target> Iterator for CrelReader<'_, E> {
    type Item = ElfRel<E>;

    #[inline(always)]
    fn next(&mut self) -> Option<ElfRel<E>> {
        self.remaining = self.remaining.checked_sub(1)?;
        let nflags = if self.is_rela { 3 } else { 2 };
        let flags = self.data[0];
        self.data = &self.data[1..];

        // The first byte combines flags with the low bits of an offset
        // delta. A large delta continues as ULEB128 and can wrap the
        // current offset.
        let delta = if flags & 0x80 != 0 {
            (read_uleb(&mut self.data) << (7 - nflags)) | ((flags & 0x7f) as u64 >> nflags)
        } else {
            (flags >> nflags) as u64
        };
        self.offset = self.offset.wrapping_add(delta << self.scale);

        if flags & 1 != 0 {
            self.r_sym += read_sleb(&mut self.data);
        }
        if flags & 2 != 0 {
            self.r_type += read_sleb(&mut self.data);
        }
        if self.is_rela && flags & 4 != 0 {
            self.addend = self.addend.wrapping_add(read_sleb(&mut self.data));
        }

        Some(ElfRel::<E>::new(self.offset, self.r_type as u32, self.r_sym as u32, self.addend))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<E: Target> ExactSizeIterator for CrelReader<'_, E> {}

// Keep next() always-inline: using rayon::iter::Either here can add a
// function call per relocation in hot loops.
enum RelocationIter<'a, E: Target> {
    Ordinary(std::iter::Copied<std::slice::Iter<'a, ElfRel<E>>>),
    Crel(CrelReader<'a, E>),
}

impl<E: Target> Iterator for RelocationIter<'_, E> {
    type Item = ElfRel<E>;

    #[inline(always)]
    fn next(&mut self) -> Option<ElfRel<E>> {
        match self {
            Self::Ordinary(iter) => iter.next(),
            Self::Crel(iter) => iter.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Ordinary(iter) => iter.size_hint(),
            Self::Crel(iter) => iter.size_hint(),
        }
    }

    #[inline(always)]
    fn fold<B, F>(self, init: B, f: F) -> B
    where
        F: FnMut(B, ElfRel<E>) -> B,
    {
        match self {
            Self::Ordinary(iter) => iter.fold(init, f),
            Self::Crel(iter) => iter.fold(init, f),
        }
    }
}

impl<E: Target> ExactSizeIterator for RelocationIter<'_, E> {}

// SHT_CREL is an experimental alternative relocation table format
// designed to reduce the size of the table. Only LLVM supports it
// at the moment.
//
// This function converts a CREL relocation table to a regular one.
fn decode_crel<E: Target>(file: &dyn fmt::Display, data: &[u8]) -> Box<[ElfRel<E>]> {
    CrelReader::<E>::new(file, data).collect()
}

impl<E: Target> ObjectFile<E> {
    pub fn id(&self) -> ObjId {
        ObjId(self.base.file_index)
    }

    /// Creates the internal object file that holds linker-synthesized
    /// symbols.
    pub fn internal() -> Self {
        let mut file =
            Self::with_base(InputFile::<E>::empty(Cow::Borrowed("<internal>")), Path::new(""));
        file.sections_parsed = true;
        file.base.set_reachable(true);
        file
    }

    fn with_base(base: InputFile<E>, archive_name: &'static Path) -> Self {
        Self {
            num_elf_sections: base.shdrs.len(),
            base,
            archive_name,
            sections: SectionList::default(),
            sections_parsed: false,
            elf_sections2: Vec::new(),
            decoded_crel: Vec::new(),
            cies: Vec::new(),
            fdes: Vec::new(),
            has_symver: Vec::new(),
            comdat_groups: Vec::new(),
            comdat_discarded: Vec::new(),
            non_comdat_groups: Vec::new(),
            debug_macro_groups: Vec::new(),
            eh_frame_sections: Vec::new(),
            sframe_sections: Vec::new(),
            sframe_fdes: Vec::new(),
            exclude_libs: false,
            gnu_properties: BTreeMap::new(),
            needs_executable_stack: false,
            origin: ObjectOrigin::Regular,
            is_gcc_offload_obj: false,
            is_rust_obj: false,
            is_dwarf32: false,
            has_init_array: false,
            has_ctors: false,
            fde_offset: 0,
            fde_size: 0,
            llvm_addrsig: None,
            debug_info_sections: Vec::new(),
            debug_pubnames: None,
            debug_pubtypes: None,
            lto_comdat_keys: Vec::new(),
            lto_comdat_signatures: Vec::new(),
            lto_comdat_discarded: Vec::new(),
            gnu_attributes: None,
            arm_vfp_args: None,
            riscv_attributes: RiscvAttributes::default(),
            got2: None,
            symtab_shndx: &[],
            num_common_symbols: 0,
        }
    }

    /// Opens an object file and reads its symbol table. Sections are read
    /// later, once COMDAT group selection is done.
    pub fn new(mf: &'static MappedFile, archive_name: &'static Path) -> Self {
        let base =
            InputFile::<E>::parse(mf, &display_file(&mf.name.to_string_lossy(), archive_name));
        let mut file = Self::with_base(base, archive_name);
        file.parse_symbols();
        file
    }

    /// Creates the object for an IR file claimed by the LTO plugin. Its
    /// symbols come from the plugin rather than from an ELF symbol table,
    /// and it has no sections.
    pub fn lto_input(
        input: &'static mold_common::plugin::Input,
        mf: &'static MappedFile,
        archive_name: &'static Path,
        elf_syms: Vec<ElfSym<E>>,
        strtab: &'static [u8],
        comdat_keys: Vec<Option<&'static [u8]>>,
    ) -> Self {
        let mut base = InputFile::<E>::empty(mf.name.to_string_lossy());
        base.mf = Some(mf);
        base.elf_syms = Cow::Owned(elf_syms);
        base.symbol_strtab = strtab;
        base.first_global = 1;
        let mut file = Self::with_base(base, archive_name);
        file.origin = ObjectOrigin::LtoInput(input);
        file.lto_comdat_signatures = vec![None; comdat_keys.len()];
        file.lto_comdat_discarded = vec![false; comdat_keys.len()];
        file.lto_comdat_keys = comdat_keys;
        file
    }

    /// The section index of the symbol at `idx`. Indices too large for
    /// the 16-bit `st_shndx` field are stored in `.symtab_shndx`.
    #[inline]
    pub fn shndx_at(&self, idx: usize) -> usize {
        let st_shndx = self.base.elf_syms[idx].st_shndx();
        self.shndx_from(idx, st_shndx)
    }

    /// Resolves an already-read symbol's section index.
    #[inline]
    pub(crate) fn shndx_from(&self, idx: usize, st_shndx: u32) -> usize {
        if st_shndx == SHN_XINDEX {
            self.symtab_shndx.get(idx).map_or(0, |bytes| E::read_u32(bytes)) as usize
        } else if st_shndx >= SHN_LORESERVE {
            0
        } else {
            st_shndx as usize
        }
    }

    /// The section at `shndx`. A section that has been converted to a
    /// mergeable one is returned as well, as a dead section: symbols
    /// defined in it keep referring to it until they're attached to
    /// fragments.
    #[inline]
    pub fn section(&self, shndx: usize) -> Option<&InputSection<E>> {
        self.sections.section(shndx)
    }

    /// Returns the logical ID of the section at `shndx`.
    #[inline]
    pub fn section_id(&self, shndx: usize) -> Option<InputSectionId> {
        self.sections.input_index(shndx).map(|index| InputSectionId::new(self.id(), index))
    }

    /// Returns a section together with its logical ID without resolving the
    /// section-header index twice.
    #[inline]
    fn section_with_id(&self, shndx: usize) -> Option<(InputSectionId, &InputSection<E>)> {
        let index = self.sections.input_index(shndx)?;
        Some((InputSectionId::new(self.id(), index), self.sections.input(index as usize)))
    }

    #[inline]
    pub fn section_mut(&mut self, shndx: usize) -> Option<&mut InputSection<E>> {
        self.sections.section_mut(shndx)
    }

    /// The regular section at `shndx`, which must exist.
    #[inline]
    pub fn section_at(&self, shndx: u32) -> &InputSection<E> {
        self.section(shndx as usize).expect("no such input section")
    }

    /// Iterates over relocations without materializing a deferred CREL table.
    #[inline(always)]
    pub(crate) fn relocation_iter(
        &self,
        relsec_idx: Option<u32>,
    ) -> impl ExactSizeIterator<Item = ElfRel<E>> + '_ {
        let Some(relsec_idx) = relsec_idx else {
            return RelocationIter::Ordinary([].iter().copied());
        };
        let index = relsec_idx as usize;
        if self.base.shdrs[index].sh_type.get() == SHT_CREL
            && !self.decoded_crel.get(index).is_some_and(Option::is_some)
        {
            let data = self.input_relocation_data(relsec_idx);
            return RelocationIter::Crel(CrelReader::<E>::new(self, data));
        }

        RelocationIter::Ordinary(self.relocations(Some(relsec_idx)).iter().copied())
    }

    /// Returns relocations for rewriting. Ordinary records live in the
    /// input's private writable mapping. A CREL table has no ordinary
    /// in-file representation, so it is rewritten in the side table, where
    /// later passes read it. A table that hasn't been decoded yet, such as
    /// one for a non-allocated section, is decoded first.
    pub fn rels_mut(&mut self, shndx: u32) -> &mut [ElfRel<E>] {
        let Some(relsec_idx) = self.section_at(shndx).relsec_idx() else {
            return &mut [];
        };
        let index = relsec_idx as usize;
        if self.base.shdrs[index].sh_type.get() == SHT_CREL
            && !self.decoded_crel.get(index).is_some_and(Option::is_some)
        {
            let decoded = decode_crel::<E>(self, self.input_relocation_data(relsec_idx));
            self.set_decoded_crel(index, decoded);
        }
        if let Some(Some(rels)) = self.decoded_crel.get_mut(index) {
            return rels.as_mut_slice();
        }

        let base = &self.base;
        let range = base.section_range(&base.shdrs[index]);
        let mf = base.mf.expect("input relocations without a mapped file");
        // SAFETY: a mutable ObjectFile owns this relocation section while
        // the returned relocation view is alive.
        rels_from_bytes_mut::<E>(unsafe { mf.data_mut(range) })
    }

    /// Gives `f` mutable access to a relocation table during the copy phase.
    ///
    /// # Safety
    ///
    /// The caller must ensure that no other task accesses this relocation
    /// table until `f` returns. Each relocation section is attached to one
    /// input section, so copying each input section exactly once satisfies
    /// that requirement.
    pub(crate) unsafe fn with_relocations_mut(
        &self,
        relsec_idx: Option<u32>,
        f: impl FnOnce(&mut [ElfRel<E>]),
    ) {
        let Some(relsec_idx) = relsec_idx else {
            f(&mut []);
            return;
        };
        let index = relsec_idx as usize;
        if let Some(Some(rels)) = self.decoded_crel.get(index) {
            // SAFETY: the caller exclusively owns this relocation table.
            unsafe { rels.with_mut_slice(f) };
            return;
        }

        let base = &self.base;
        let range = base.section_range(&base.shdrs[index]);
        let mf = base.mf.expect("input relocations without a mapped file");
        // SAFETY: the caller exclusively owns this relocation section until
        // f returns.
        f(rels_from_bytes_mut::<E>(unsafe { mf.data_mut(range) }));
    }

    fn set_decoded_crel(&mut self, index: usize, rels: Box<[ElfRel<E>]>) {
        if self.decoded_crel.len() <= index {
            self.decoded_crel.resize_with(self.num_elf_sections, || None);
        }
        debug_assert!(self.decoded_crel[index].is_none());
        self.decoded_crel[index] = Some(DecodedRelocations::new(rels));
    }

    #[inline]
    pub fn merge_info(&self, shndx: usize) -> Option<&MergeInfo> {
        self.sections.merge_info(shndx)
    }

    /// The section the symbol at `idx` is defined in.
    #[inline]
    pub fn symbol_section(&self, idx: usize) -> Option<&InputSection<E>> {
        self.section(self.shndx_at(idx))
    }

    /// Whether the symbol at `idx` is defined in a discarded COMDAT group.
    #[inline]
    pub fn is_discarded_comdat(&self, idx: usize) -> bool {
        self.is_discarded_comdat_sym(idx, &self.base.elf_syms[idx])
    }

    #[inline]
    fn is_discarded_comdat_sym(&self, idx: usize, esym: &ElfSym<E>) -> bool {
        if self.comdat_discarded.is_empty() || esym.is_abs() || esym.is_common() {
            return false;
        }
        self.comdat_discarded[self.shndx_from(idx, esym.st_shndx())]
    }

    /// Iterates over the live regular sections.
    #[inline]
    pub fn input_sections(&self) -> impl Iterator<Item = &InputSection<E>> {
        self.sections.regular()
    }

    #[inline]
    pub fn merge_infos(&self) -> impl Iterator<Item = &MergeInfo> {
        self.sections.merge_infos()
    }

    /// The section indices of a group's members, read from its SHT_GROUP
    /// section at `shndx` as they are needed.
    #[inline]
    pub fn group_members(&self, shndx: u32) -> impl Iterator<Item = u32> + '_ {
        let bytes = self.base.section_contents_from_shdr(&self.base.shdrs[shndx as usize]);
        let is_little_endian = self.base.is_little_endian;
        bytes.as_chunks::<4>().0.iter().skip(1).map(move |b| {
            let b = [b[0], b[1], b[2], b[3]];
            if is_little_endian { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) }
        })
    }

    /// Marks a section dead along with its FDEs.
    pub fn kill_section(&self, shndx: usize) {
        if let Some(isec) = self.section(shndx)
            && isec.kill()
        {
            for fde in isec.fdes(self) {
                fde.kill();
            }
        }
    }

    // Read global symbols before archive extraction so they can participate in
    // symbol resolution without constructing input sections.
    fn parse_symbols(&mut self) {
        if let Some(idx) = self.base.find_section(SHT_SYMTAB) {
            let shdr = &self.base.shdrs[idx];
            // In ELF, all local symbols precede global symbols in the symbol
            // table. sh_info holds the index of the first global symbol.
            self.base.first_global = shdr.sh_info.get() as usize;
            let contents = self.base.section_contents(idx);
            if !contents.len().is_multiple_of(size_of::<ElfSym<E>>()) {
                fatal!("{self}: corrupted section");
            }
            self.base.elf_syms = Cow::Borrowed(records_from_bytes::<ElfSym<E>>(contents));
            self.base.symbol_strtab = self.base.section_contents(shdr.sh_link.get() as usize);

            if let Some(idx) = self.base.find_section(SHT_SYMTAB_SHNDX) {
                let bytes = self.base.section_contents(idx);
                self.symtab_shndx = bytes.as_chunks::<4>().0;
            }
        }
    }

    pub(crate) fn register_global_symbols(&mut self, args: &Args, bins: &mut Bins<SymbolSlot>) {
        let n = self.base.elf_syms.len();
        if n == 0 {
            return;
        }
        static COUNTER: Counter = Counter::new("all_syms");
        COUNTER.add(n as i64);

        self.base.symbols = vec![SymbolId::DISCARDED_COMDAT; n];
        let num_globals = n.saturating_sub(self.base.first_global);
        self.has_symver = vec![false; num_globals];
        self.base.symbol_name_lengths.clear();
        self.base.symbol_name_lengths.reserve(n);
        for esym in self.base.elf_syms.iter().take(self.base.first_global) {
            let name = cstr_at(self.base.symbol_strtab, esym.st_name() as usize);
            self.base.symbol_name_lengths.push(NameLen::new(name.len()));
        }

        // Register global symbols
        for (i, slot) in self.base.symbols.iter_mut().enumerate().skip(self.base.first_global) {
            let esym = &self.base.elf_syms[i];
            if esym.is_common() {
                self.num_common_symbols += 1;
            }

            // Find the name length and version separator in one scan.
            let strtab = self.base.symbol_strtab.get(esym.st_name() as usize..).unwrap_or_default();
            let pos = memchr::memchr2(0, b'@', strtab).unwrap_or(strtab.len());
            let len =
                pos + if strtab.get(pos) == Some(&b'@') { cstr_at(strtab, pos).len() } else { 0 };
            self.base.symbol_name_lengths.push(NameLen::new(len));
            let mut key = &strtab[..len];
            let name = &key[..pos];

            // Parse the symbol version after '@'
            if pos != len {
                let ver = &key[pos..];
                if ver.starts_with(b"@@") {
                    key = name;
                }
                if ver != b"@" {
                    self.has_symver[i - self.base.first_global] = true;
                }
            }

            // Handle --wrap option
            if esym.is_undef() && !args.wrap.is_empty() {
                if let Some(real) = key.strip_prefix(b"__real_")
                    && args.wrap.contains(real)
                {
                    key = &key[7..];
                } else if args.wrap.contains(key) {
                    key = leak_bytes([b"__wrap_", key].concat());
                }
            }
            bins.record(key, SymbolSlot::new(slot));
        }
    }

    // Read section groups and detect GCC offload objects. COMDAT groups and
    // offload objects affect which input sections can be discarded before LTO.
    // Return the names of exceptional signatures in group order.
    fn read_section_metadata(&mut self) -> Vec<&'static [u8]> {
        debug_assert!(!self.sections_parsed);
        let mut names = Vec::new();

        for (i, shdr) in self.base.shdrs.iter().enumerate() {
            let (sh_type, sh_flags) = (shdr.sh_type.get(), shdr.sh_flags.get());

            if sh_flags & SHF_EXCLUDE as u64 != 0
                && self.base.section_name(i).starts_with(b".gnu.offload_lto_.symtab.")
            {
                self.is_gcc_offload_obj = true;
            }

            if sh_type != SHT_GROUP {
                continue;
            }
            if shdr.sh_info.get() as usize >= self.base.elf_syms.len() {
                fatal!("{self}: invalid symbol index");
            }

            let esym = &self.base.elf_syms[shdr.sh_info.get() as usize];
            let name = if esym.st_type() == STT_SECTION {
                self.base
                    .section_name(self.shndx_from(shdr.sh_info.get() as usize, esym.st_shndx()))
            } else {
                self.base.symbol_name_in(shdr.sh_info.get() as usize)
            };

            let contents = self.base.section_contents_from_shdr(shdr);
            if contents.len() < 4 {
                fatal!("{self}: empty SHT_GROUP");
            }
            let kind = E::read_u32(contents);
            if kind == 0 {
                self.non_comdat_groups.push(i as u32);
                continue;
            }
            if kind != GRP_COMDAT {
                fatal!("{self}: unsupported SHT_GROUP format");
            }

            // With -g3, GCC puts the .debug_macro contents of each header
            // file into a COMDAT group, but the CU's own .debug_macro section
            // outside the group refers to it, which the ELF spec doesn't
            // allow. If we discarded a duplicate group, the references to it
            // would be resolved to 0, breaking the macro information. So we
            // keep all copies of such groups.
            // https://github.com/rui314/mold/issues/438
            if name.starts_with(b"wm4.") {
                self.debug_macro_groups.push(i as u32);
                continue;
            }

            // Reuse the version flag from registration. A bare trailing '@'
            // has no version flag but still needs its complete signature name.
            let is_own_global = esym.st_type() != STT_SECTION
                && esym.st_bind() != STB_LOCAL
                && !esym.is_undef()
                && !self.has_symver[shdr.sh_info.get() as usize - self.base.first_global]
                && !name.ends_with(b"@");

            let signature = if is_own_global {
                self.base.symbols[shdr.sh_info.get() as usize]
            } else {
                names.push(name);
                SymbolId::DISCARDED_COMDAT
            };
            self.comdat_groups.push(ComdatGroupRef::new(i as u32, signature));
        }
        names
    }

    // Most groups already have a global symbol and can record their claim
    // immediately. Only exceptional signatures need to be interned by name.
    pub(crate) fn register_comdat_signatures<'a>(
        &'a mut self,
        symbols: &SymbolTable,
        bins: &mut Bins<&'a mut SymbolId>,
        pending: &mut Vec<(ObjId, u32)>,
    ) {
        // IR files have a signature per symbol. Intern the keys now but
        // give regular objects the first chance to claim their groups.
        if self.is_lto_input() {
            let keys = std::mem::take(&mut self.lto_comdat_keys);
            for (key, slot) in keys.into_iter().zip(&mut self.lto_comdat_signatures) {
                if let Some(key) = key {
                    bins.record(key, slot.insert(SymbolId::NONE));
                }
            }
            return;
        }

        if !self.base.is_reachable() {
            return;
        }
        let names = if self.base.mf.is_some() && !self.sections_parsed {
            self.read_section_metadata()
        } else {
            Vec::new()
        };

        let mut names = names.into_iter();
        let id = self.id();
        let priority = self.base.priority;
        let is_lto_output = matches!(self.origin, ObjectOrigin::LtoOutput);
        for (i, group) in self.comdat_groups.iter_mut().enumerate() {
            let sig = group.signature();
            if sig == SymbolId::DISCARDED_COMDAT {
                let key = names.next().unwrap();
                bins.record(key, &mut group.signature_and_owner);
                pending.push((id, i as u32));
            } else {
                symbols[sig].record_comdat_owner(priority, is_lto_output);
            }
        }
        debug_assert!(names.next().is_none());
    }

    fn read_arm_attributes(&mut self, data: &'static [u8]) {
        let mut fp_model = 0;
        let mut vfp_args = 0;
        let result = parse_attributes::<E>(data, b"aeabi\0", |tag, val, _| match tag {
            23 => fp_model = val, // Tag_ABI_FP_number_model
            28 => vfp_args = val, // Tag_ABI_VFP_args
            _ => {}
        });
        if result.is_none() {
            error!("{self}: malformed .ARM.attributes section");
            return;
        }

        // An omitted Tag_ABI_VFP_args means soft or softfp. Ignore files
        // that don't use floating point (e.g. most assembly files) or
        // explicitly accept both calling conventions (3).
        if fp_model != 0 && vfp_args != 3 {
            self.arm_vfp_args = Some(vfp_args as u8);
        }
    }

    // AArch64 build attributes. GCC 16 records -mbranch-protection in them
    // instead of in .note.gnu.property. Tag N of the aeabi_feature_and_bits
    // subsection corresponds to bit N of GNU_PROPERTY_AARCH64_FEATURE_1_AND,
    // so we merge them into the property.
    //
    // 'A' [ <subsection-length> "subsection-name" <optional> <type> [ <tag> <value> ]* ]*
    fn read_arm64_attributes(&mut self, data: &'static [u8]) {
        let Some(mut data) = data.strip_prefix(b"A") else {
            return;
        };
        while !data.is_empty() {
            let size = E::read_u32(data) as usize;
            let p = &data[4..size];
            data = &data[size..];

            if let Some(p) = p.strip_prefix(b"aeabi_feature_and_bits\0") {
                // Skip the optional and type fields, which are always 1 and
                // 0 (ULEB128) for this subsection.
                let mut p = &p[2..];
                let mut features = 0;
                while !p.is_empty() {
                    let tag = read_uleb(&mut p);
                    if read_uleb(&mut p) == 1 && tag < 32 {
                        features |= 1 << tag;
                    }
                }
                *self.gnu_properties.entry(GNU_PROPERTY_AARCH64_FEATURE_1_AND).or_insert(0) |=
                    features;
            }
        }
    }

    // <format-version>
    // [ <section-length> "vendor-name" [ <file-tag> <size> <attribute>*]+ ]*
    fn read_riscv_attributes(&mut self, data: &'static [u8]) {
        if data.is_empty() {
            fatal!("{self}: corrupted .riscv.attributes section");
        }
        if data[0] != b'A' {
            return;
        }
        let mut data = &data[1..];

        while !data.is_empty() {
            let sz = E::read_u32(data) as usize;
            if sz < 4 || data.len() < sz {
                fatal!("{self}: corrupted .riscv.attributes section");
            }
            let mut p = &data[4..sz];
            data = &data[sz..];

            let Some(rest) = p.strip_prefix(b"riscv\0") else {
                continue;
            };
            p = rest;
            if p.first() != Some(&(ELF_TAG_FILE as u8)) {
                fatal!("{self}: corrupted .riscv.attributes section");
            }
            p = &p[5..]; // skip the tag and the sub-sub-section size

            while !p.is_empty() {
                let tag = read_uleb(&mut p) as u32;
                match tag {
                    ELF_TAG_RISCV_STACK_ALIGN => {
                        self.riscv_attributes.stack_align = Some(read_uleb(&mut p))
                    }
                    ELF_TAG_RISCV_ARCH => {
                        let end = p.iter().position(|&b| b == 0).unwrap_or(p.len());
                        self.riscv_attributes.arch = Some(&p[..end]);
                        p = &p[(end + 1).min(p.len())..];
                    }
                    ELF_TAG_RISCV_UNALIGNED_ACCESS => {
                        self.riscv_attributes.unaligned_access = read_uleb(&mut p) != 0
                    }
                    // Skip other attributes. An attribute with an odd tag number
                    // has a NUL-terminated string value, and one with an even tag
                    // number has a ULEB128 value.
                    _ if tag % 2 == 1 => {
                        let end = p.iter().position(|&b| b == 0).unwrap_or(p.len());
                        p = &p[(end + 1).min(p.len())..];
                    }
                    _ => {
                        read_uleb(&mut p);
                    }
                }
            }
        }
    }

    fn initialize_sections(&mut self, args: &Args, id: ObjId) {
        // Read sections
        let shdrs = self.base.shdrs;
        let expected_reloc_type = if E::IS_RELA { SHT_RELA } else { SHT_REL };
        for (i, shdr) in shdrs.iter().enumerate() {
            // The COMDAT bitmap is empty if no group has been discarded.
            if self.comdat_discarded.get(i).is_some_and(|&discarded| discarded) {
                continue;
            }

            let (sh_type, flags) = (shdr.sh_type.get(), shdr.sh_flags.get());
            if flags & SHF_EXCLUDE as u64 != 0
                && flags & SHF_ALLOC as u64 == 0
                && sh_type != SHT_LLVM_ADDRSIG
                && !args.relocatable
            {
                continue;
            }

            if E::FAMILY == Family::Arm64 && sh_type == SHT_AARCH64_ATTRIBUTES {
                let contents = self.base.section_contents_from_shdr(shdr);
                self.read_arm64_attributes(contents);
                continue;
            }
            if E::FAMILY == Family::Arm32 && sh_type == SHT_ARM_ATTRIBUTES {
                let contents = self.base.section_contents_from_shdr(shdr);
                self.read_arm_attributes(contents);
                continue;
            }
            if E::IS_RISCV && sh_type == SHT_RISCV_ATTRIBUTES {
                let contents = self.base.section_contents_from_shdr(shdr);
                self.read_riscv_attributes(contents);
                continue;
            }
            // MIPS merges these records after archive member selection.
            if E::IS_MIPS
                && matches!(sh_type, SHT_MIPS_ABIFLAGS | SHT_MIPS_REGINFO | SHT_MIPS_OPTIONS)
            {
                continue;
            }

            match sh_type {
                SHT_GROUP | SHT_SYMTAB | SHT_SYMTAB_SHNDX | SHT_STRTAB | SHT_NULL => {}
                SHT_REL | SHT_RELA => {
                    // Relocations are attached to their sections below.
                }
                SHT_CREL => {
                    let target = shdr.sh_info.get() as usize;
                    let Some(target_flags) =
                        self.base.shdrs.get(target).map(|shdr| shdr.sh_flags.get())
                    else {
                        continue;
                    };
                    let target_is_alloc = target_flags & SHF_ALLOC as u64 != 0;
                    if target_is_alloc || args.relocatable || args.emit_relocs {
                        let contents = self.base.section_contents_from_shdr(shdr);
                        let decoded = decode_crel::<E>(self, contents);

                        self.set_decoded_crel(i, decoded);
                    }
                    // Relocations are attached to their sections below.
                }
                _ => {
                    let name = cstr_at(self.base.shstrtab, shdr.sh_name.get() as usize);
                    if !is_known_section_type::<E>(shdr) {
                        fatal!(
                            "{self}: {}: unsupported section type: 0x{:x}",
                            display(name),
                            shdr.sh_type.get()
                        );
                    }

                    // In GNU linkers, the .note.GNU-stack section controls
                    // whether the stack area is executable. We ignore that
                    // section because silently making the stack area executable
                    // is too dangerous. Tell our users about the difference if
                    // that matters.
                    if name == b".note.GNU-stack" && !args.relocatable {
                        if flags & SHF_EXECINSTR as u64 != 0 {
                            if !args.z_execstack && !args.z_execstack_if_needed {
                                warn!(
                                    "{self}: this file may cause a segmentation fault because it requires an executable stack. See https://github.com/rui314/mold/tree/main/docs/execstack.md for more info."
                                );
                            }
                            self.needs_executable_stack = true;
                        }
                        continue;
                    }

                    if name == b".note.gnu.property" {
                        let contents = self.base.section_contents_from_shdr(shdr);
                        for (ty, val) in gnu_properties::<E>(contents) {
                            *self.gnu_properties.entry(ty).or_insert(0) |= val;
                        }
                        continue;
                    }

                    // Ignore a build-id section in an input file. This doesn't normally
                    // happen, but you can create such an object file with
                    // `ld.bfd -r --build-id`.
                    if name == b".note.gnu.build-id" {
                        continue;
                    }

                    // Ignore these sections for compatibility with old glibc i386 CRT files.
                    if name == b".gnu.linkonce.t.__x86.get_pc_thunk.bx"
                        || name == b".gnu.linkonce.t.__i686.get_pc_thunk.bx"
                    {
                        continue;
                    }

                    // Also ignore this for compatibility with ICC
                    if name == b".gnu.linkonce.d.DW.ref.__gxx_personality_v0" {
                        continue;
                    }

                    // Ignore debug sections if --strip-all or --strip-debug is given.
                    if (args.strip_all || args.strip_debug) && is_debug_section(shdr, name) {
                        continue;
                    }

                    // Ignore sections specified by --discard-section.
                    if !args.discard_section.is_empty() && args.discard_section.contains(name) {
                        continue;
                    }

                    if sh_type == SHT_GNU_ATTRIBUTES
                        && crate::chunks::gnu_attributes::is_supported::<E>()
                    {
                        self.gnu_attributes = Some(i as u32);
                        continue;
                    }

                    if name == b".comment"
                        && self.base.section_contents_from_shdr(shdr).starts_with(b"rustc ")
                    {
                        self.is_rust_obj = true;
                    }

                    // If an output file doesn't have a section header (i.e.
                    // --oformat=binary is given), we discard all non-memory-allocated
                    // sections. This is because without a section header, we can't find
                    // their places in an output file in the first place.
                    if args.oformat_binary && flags & SHF_ALLOC as u64 == 0 {
                        continue;
                    }

                    let isec = InputSection::new(self, id, i as u32, shdr, BStr::new(name));

                    // Save .llvm_addrsig for --icf=safe.
                    if shdr.sh_type.get() == SHT_LLVM_ADDRSIG && !args.relocatable {
                        // sh_link should be the index of the symbol table
                        // section. Tools that mutate the symbol table, such as
                        // objcopy or `ld -r`, tend to not preserve sh_link, so
                        // we ignore such a section.
                        if shdr.sh_link.get() != 0 {
                            self.llvm_addrsig = Some(isec.contents());
                        }
                        continue;
                    }

                    if matches!(
                        shdr.sh_type.get(),
                        SHT_INIT_ARRAY | SHT_FINI_ARRAY | SHT_PREINIT_ARRAY
                    ) {
                        self.has_init_array = true;
                    }
                    if name == b".ctors"
                        || name.starts_with(b".ctors.")
                        || name == b".dtors"
                        || name.starts_with(b".dtors.")
                    {
                        self.has_ctors = true;
                    }
                    if name == b".eh_frame" {
                        self.eh_frame_sections.push(i as u32);
                    }
                    if E::SUPPORTS_SFRAME && name == b".sframe" {
                        self.sframe_sections.push(i as u32);
                    }
                    if name == b".debug_info" && flags & SHF_ALLOC as u64 == 0 {
                        self.debug_info_sections.push(i as u32);
                    }
                    if E::FAMILY == Family::Ppc32 && name == b".got2" {
                        self.got2 = Some(i as u32);
                    }

                    if args.gdb_index {
                        // Save debug sections for --gdb-index.
                        if name == b".debug_gnu_pubnames" {
                            self.debug_pubnames = Some(i as u32);
                            isec.kill();
                        }
                        if name == b".debug_gnu_pubtypes" {
                            // If --gdb-index is given, contents of .debug_gnu_pubnames and
                            // .debug_gnu_pubtypes are copied to .gdb_index, so keeping them in
                            // an output file is just a waste of space.
                            self.debug_pubtypes = Some(i as u32);
                            isec.kill();
                        }
                        if name == b".debug_types" {
                            // .debug_types is similar to .debug_info but
                            // contains type info only. It exists only in
                            // DWARF 4 and has been removed in DWARF 5. Neither
                            // GCC nor Clang generates it by default
                            // (-fdebug-types-section is needed). As such there
                            // is probably little need to support it.
                            fatal!(
                                "{self}: mold's --gdb-index is not compatible with .debug_types; to fix this error, remove -fdebug-types-section and recompile"
                            );
                        }
                    }

                    static COUNTER: Counter = Counter::new("regular_sections");
                    COUNTER.increment();
                    self.sections.insert(i, isec);
                }
            }
        }

        // Attach relocation sections to their target sections.
        for (i, shdr) in shdrs.iter().enumerate() {
            let sh_type = shdr.sh_type.get();
            if sh_type != expected_reloc_type && sh_type != SHT_CREL {
                continue;
            }
            let target = shdr.sh_info.get() as usize;
            if self.section(target).is_none() {
                continue;
            }

            let has_relocs = if sh_type == SHT_CREL {
                if let Some(Some(decoded)) = self.decoded_crel.get(i) {
                    !decoded.is_empty()
                } else {
                    let contents = self.base.section_contents_from_shdr(shdr);
                    CrelReader::<E>::new(self, contents).len() != 0
                }
            } else {
                shdr.sh_size.get() != 0
            };

            let isec = self.section_mut(target).unwrap();
            debug_assert!(!isec.has_relsec());
            isec.set_relsec(i as u32, has_relocs);
        }

        // Attach .arm.exidx sections to their corresponding sections
        if E::FAMILY == Family::Arm32 {
            let pairs: Vec<(usize, usize)> = self
                .input_sections()
                .filter(|isec| isec.sh_type(self) == SHT_ARM_EXIDX)
                .map(|isec| {
                    (
                        self.base.shdrs[isec.shndx as usize].sh_link.get() as usize,
                        isec.shndx as usize,
                    )
                })
                .collect();
            for (target, exidx) in pairs {
                if let Some(isec) = self.section_mut(target) {
                    isec.set_exidx(exidx as u32);
                }
            }
        }
    }

    // We sort relocations by offset to match them to .eh_frame and
    // .sframe records in a single pass. On RISC-V and LoongArch, we
    // sort relocations in all allocated sections for linker relaxation.
    fn sort_relocations(&mut self) {
        let is_sorted =
            |isec: &InputSection<E>| isec.rels(self).iter().map(|r| r.r_offset()).is_sorted();
        let sections: Vec<u32> = if E::IS_RISCV || E::IS_LOONGARCH {
            self.input_sections()
                .filter(|isec| isec.is_alive() && isec.is_alloc() && !is_sorted(isec))
                .map(|isec| isec.shndx)
                .collect()
        } else {
            self.eh_frame_sections
                .iter()
                .chain(&self.sframe_sections)
                .copied()
                .filter(|&i| !is_sorted(self.section_at(i)))
                .collect()
        };
        for shndx in sections {
            self.rels_mut(shndx).sort_by_key(|r| r.r_offset());
        }
    }

    // Construct sections after COMDAT ownership is known. Members of losing groups
    // are normally skipped. If another selection will run after LTO, construct
    // them too so a different copy can become live.
    pub(crate) fn parse_sections(
        &mut self,
        args: &Args,
        id: ObjId,
        allocator: &ParallelSymbolAllocator<'_>,
        keep_discarded_comdat: bool,
    ) {
        debug_assert!(!self.sections_parsed);
        let n = self.base.shdrs.len();
        self.sections = SectionList::new(n, self.num_common_symbols as usize);

        if !keep_discarded_comdat && !self.comdat_groups.is_empty() {
            let mut discarded = vec![false; n];
            for group in self.comdat_groups.iter().filter(|group| !group.is_owner()) {
                for member in self.group_members(group.sect_idx) {
                    if let Some(slot) = discarded.get_mut(member as usize) {
                        *slot = true;
                    }
                }
            }
            self.comdat_discarded = discarded;
        }

        let count = self.num_local_symbols();
        // SAFETY: initialize_local_symbols fills all `count` slots, including
        // any unused tail, before the parallel allocator publishes the final
        // symbol-table length.
        unsafe {
            allocator.allocate(count, |base_id, slots| {
                self.initialize_sections(args, id);
                self.initialize_local_symbols(id, base_id, slots);
                self.sort_relocations();
                self.sections_parsed = true;
            });
        }
    }

    /// The number of local symbols this file contributes to the symbol
    /// table: the null symbol plus every local not in a discarded COMDAT.
    pub fn num_local_symbols(&self) -> usize {
        if self.base.elf_syms.is_empty() {
            return 0;
        }
        1 + (1..self.base.first_global).filter(|&i| !self.is_discarded_comdat(i)).count()
    }

    /// Fills in the local symbols. `slots` has `num_local_symbols()`
    /// entries whose ids start at `base_id`; every one of them is
    /// initialized, those left over with blank symbols.
    pub fn initialize_local_symbols(
        &mut self,
        id: ObjId,
        base_id: SymbolId,
        slots: &mut [MaybeUninit<Symbol>],
    ) {
        let mut next = 0;
        if !slots.is_empty() && !self.base.elf_syms.is_empty() {
            next = self.initialize_local_symbols_into(id, base_id, slots);
        }
        for slot in &mut slots[next..] {
            slot.write(Symbol::new(BStr::new(b"")));
        }
    }

    /// Returns the number of slots written.
    fn initialize_local_symbols_into(
        &mut self,
        id: ObjId,
        base_id: SymbolId,
        slots: &mut [MaybeUninit<Symbol>],
    ) -> usize {
        let file_id = FileId::Obj(id);

        let mut first = Symbol::new(BStr::new(b""));
        first.set_file(file_id);
        first.set_sym_idx(0);
        slots[0].write(first);
        self.base.symbols[0] = base_id;

        let mut next = 1;
        for i in 1..self.base.first_global {
            let esym = &self.base.elf_syms[i];
            if esym.is_common() {
                fatal!("{self}: common local symbol?");
            }
            if self.is_discarded_comdat_sym(i, esym) {
                self.base.symbols[i] = SymbolId::DISCARDED_COMDAT;
                continue;
            }

            // shndx_from maps SHN_ABS to the null section.
            let shndx = self.shndx_from(i, esym.st_shndx());
            let name: &'static [u8] = if esym.st_type() == STT_SECTION {
                match self.section(shndx) {
                    Some(isec) => isec.name(self),
                    None => self.base.section_name(shndx),
                }
            } else {
                self.base.symbol_name_in(i)
            };

            let mut sym = Symbol::new(BStr::new(name));
            sym.set_file(file_id);
            sym.value = esym.st_value();
            sym.set_sym_idx(i as u32);
            sym.set_esym(esym);
            sym.set_rust(self.is_rust_obj);
            if let Some(section) = self.section_id(shndx) {
                sym.set_input_section(section);
            }
            slots[next].write(sym);
            self.base.symbols[i] = SymbolId(base_id.0 + next as u32);
            next += 1;
        }
        debug_assert_eq!(next, slots.len());
        next
    }

    // .eh_frame contains data records explaining how to handle exceptions.
    // When an exception is thrown, the runtime searches for a record in
    // .eh_frame with the current program counter as a key. A record that
    // covers the current PC explains how to find a handler and how to
    // transfer control to it.
    //
    // Unlike most other sections, the linker has to parse .eh_frame contents
    // for the following reasons:
    //
    // - There's usually only one .eh_frame section for each object file,
    //   which explains how to handle exceptions for all functions in the same
    //   object. If we just copy them, the resulting .eh_frame section will
    //   contain lots of records for dead sections (i.e. de-duplicated inline
    //   functions). We want to copy only records for live functions.
    //
    // - .eh_frame contains two types of records: CIE and FDE. There's usually
    //   only one CIE at the beginning of the .eh_frame section followed by
    //   FDEs. Compilers usually emit identical CIE records for all object
    //   files. We want to merge identical CIEs in an output .eh_frame section
    //   to reduce the section size.
    //
    // - Scanning a .eh_frame section to find a record is an O(n) operation
    //   where n is the number of records in the section. To reduce it to
    //   O(log n), the linker creates a .eh_frame_hdr section. The section
    //   contains a sorted list of [an address in .text, an FDE address whose
    //   coverage starts at the .text address] to make binary search doable.
    //   In order to create .eh_frame_hdr, the linker has to read .eh_frame.
    //
    // This function parses an input .eh_frame section.
    pub fn parse_ehframe(&mut self) {
        let eh_frame_sections = std::mem::take(&mut self.eh_frame_sections);
        for &shndx in &eh_frame_sections {
            let isec = self.section_at(shndx);
            let contents = isec.contents();
            let relsec_idx = isec.relsec_idx();
            let rels = isec.rels(self);
            let cies_begin = self.cies.len();
            let mut new_cies: Vec<CieRecord> = Vec::new();
            let mut new_fdes: Vec<FdeRecord> = Vec::new();

            // Read CIEs and FDEs until empty.
            let mut rel_idx = 0;
            let mut pos = 0;
            while pos + 4 <= contents.len() {
                let size = E::read_u32(&contents[pos..]) as usize;
                if size == 0 {
                    break;
                }
                let begin_offset = pos;
                let end_offset = pos + size + 4;
                let id = E::read_u32(&contents[pos + 4..]);
                pos = end_offset;

                let rel_begin = rel_idx;
                while rel_idx < rels.len() && (rels[rel_idx].r_offset() as usize) < end_offset {
                    rel_idx += 1;
                }

                if id == 0 {
                    // This is a CIE.
                    let mut cie = CieRecord {
                        section: shndx,
                        contents,
                        input_offset: begin_offset as u32,
                        output_offset: 0,
                        rel_idx: rel_begin as u32,
                        relsec_idx,
                        icf_idx: 0,
                        fde_ptr_size: 0,
                        is_leader: false,
                    };
                    cie.fde_ptr_size =
                        parse_fde_encoding::<E>(self, isec, &contents[begin_offset..end_offset]);
                    new_cies.push(cie);
                } else {
                    // This is an FDE.
                    if rel_begin == rel_idx || rels[rel_begin].r_sym() == 0 {
                        // The FDE has no valid relocation, which means it is
                        // dead from the beginning. Compilers usually don't
                        // create such an FDE, but `ld -r` tends to generate
                        // such dead FDEs.
                        continue;
                    }
                    if rels[rel_begin].r_offset() as usize - begin_offset != 8 {
                        fatal!(
                            "{}: FDE's first relocation should have offset 8",
                            isec.display(self)
                        );
                    }
                    // The function may belong to a discarded COMDAT group.
                    if self.symbol_section(rels[rel_begin].r_sym() as usize).is_none() {
                        continue;
                    }
                    new_fdes.push(FdeRecord::new(begin_offset as u32, rel_begin as u32));
                }
            }

            // Associate CIEs with FDEs.
            for fde in &mut new_fdes {
                let off = fde.input_offset as usize + 4;
                let cie_offset = E::read_i32(&contents[off..]) as i64;
                let target = off as i64 - cie_offset;
                // CIEs were appended in input-offset order.
                let Ok(ci) = new_cies.binary_search_by_key(&target, |c| i64::from(c.input_offset))
                else {
                    fatal!("{}: bad FDE pointer", isec.display(self));
                };
                fde.cie_idx = (cies_begin + ci) as u16;
            }

            self.cies.extend(new_cies);
            self.fdes.extend(new_fdes);
            self.kill_section(shndx as usize);
        }
        self.eh_frame_sections = eh_frame_sections;

        // We assume that FDEs for the same input section are contiguous
        // in the `fdes` vector.
        let section_of = |file: &Self, fde: &FdeRecord| -> usize {
            let rel = fde.rels(file)[0];
            file.shndx_at(rel.r_sym() as usize)
        };
        let mut fdes = std::mem::take(&mut self.fdes);
        fdes.sort_by_cached_key(|fde| {
            let shndx = section_of(self, fde);
            self.section_at(shndx as u32).priority(self)
        });

        // Associate FDEs with input sections.
        let mut i = 0;
        while i < fdes.len() {
            let begin = i;
            let shndx = section_of(self, &fdes[i]);
            i += 1;
            while i < fdes.len() && section_of(self, &fdes[i]) == shndx {
                i += 1;
            }
            fdes[i - 1].is_last = true;
            if self.section_at(shndx as u32).is_alive() {
                self.section_mut(shndx).unwrap().fde_begin = begin as u32;
            } else {
                for fde in &fdes[begin..i] {
                    fde.kill();
                }
            }
        }
        self.fdes = fdes;
    }

    // .sframe is a compact stack-unwinding format. Just like .eh_frame, the
    // linker has to understand its contents: an output .sframe section is a
    // single header followed by a PC-sorted index of function descriptor
    // entries (FDEs) and a blob of frame row entries (FREs). This function
    // parses an input .sframe section into individual FDEs so that we can
    // later drop the dead ones, sort the survivors and rewrite the header.
    //
    // Unlike .eh_frame, the variable-length FRE data carries no relocations,
    // so we copy it to the output verbatim. The only relocated field is each
    // FDE's func_start, which points to the function the FDE describes; we
    // use it both to find the function (for garbage collection and to obtain
    // its output address) and to re-emit a PC-relative offset.
    pub fn parse_sframe(&mut self) {
        let Some(abi) = E::SFRAME_ABI else {
            return;
        };
        let sections = std::mem::take(&mut self.sframe_sections);
        for &shndx in &sections {
            // The input section is consumed by the linker; it's not copied to the
            // output as-is but reconstructed into ctx.sframe.
            self.kill_section(shndx as usize);
            let isec = self.section_at(shndx);
            let data = isec.contents();

            // GNU assembler emits an empty .sframe section for an input file that
            // needs no unwind info (e.g. glibc's Scrt1.o assembled by gas 2.45).
            if data.is_empty() {
                continue;
            }

            if data.len() < size_of::<SFrameHeader<E>>() {
                fatal!("{}: corrupted .sframe section", isec.display(self));
            }
            let hdr = SFrameHeader::<E>::parse(data);
            if hdr.magic.get() != SFRAME_MAGIC {
                fatal!("{}: corrupted .sframe section", isec.display(self));
            }
            if hdr.abi_arch != abi {
                fatal!("{}: .sframe is incompatible with {}", isec.display(self), E::NAME);
            }
            // We support only SFrame Version 3. A section written in an older
            // version (e.g. by an old assembler) isn't an error; we just ignore
            // it, so the functions it covers won't have SFrame info in the output.
            if hdr.version != 3 {
                continue;
            }

            let hdr_len = size_of::<SFrameHeader<E>>() + hdr.auxhdr_len as usize;
            let fde_off = hdr_len + hdr.fdeoff.get() as usize;
            let fre_off = hdr_len + hdr.freoff.get() as usize;
            let rels = isec.rels(self);
            let mut rel_idx = 0;
            let mut new_fdes = Vec::new();

            for i in 0..hdr.num_fdes.get() as usize {
                let idx_off = fde_off + i * size_of::<SFrameFdeIdx<E>>();
                let ent = SFrameFdeIdx::<E>::parse(&data[idx_off..]);

                // Find the relocation for this FDE's func_start field. An FDE without
                // one isn't tied to any function (`ld -r` can emit such dead FDEs),
                // so we drop it.
                while rel_idx < rels.len() && (rels[rel_idx].r_offset() as usize) < idx_off {
                    rel_idx += 1;
                }
                if rel_idx == rels.len() || rels[rel_idx].r_offset() as usize != idx_off {
                    continue;
                }
                let rel = &rels[rel_idx];
                let off = fre_off + ent.func_start_fre_off.get() as usize;

                let Some(func) = self.symbol_section(rel.r_sym() as usize) else {
                    continue;
                };
                let fre = &data[off..off + sframe_fre_block_size::<E>(data, off)];
                new_fdes.push(SFrameFde {
                    section: func.shndx,
                    sym: self.base.symbols[rel.r_sym() as usize],
                    addend: rel.r_addend(),
                    fre,
                    func_size: ent.func_size.get(),
                    num_fres: E::read_u16(&data[off..]) as u32,
                });
            }
            self.sframe_fdes.extend(new_fdes);
        }
        self.sframe_sections = sections;
    }

    // Create fragment metadata for eligible SHF_MERGE input sections and mark
    // the original sections dead.
    pub fn convert_mergeable_sections(
        &mut self,
        ctx_args: &Args,
        merged: &RwLock<Vec<MergedSection<E>>>,
        cache: &mut MergedSectionCache,
    ) {
        let mut sections = std::mem::take(&mut self.sections);
        for i in 0..sections.len() {
            let Some(isec) = sections.section(i) else {
                continue;
            };
            if isec.sh_size == 0 || isec.has_relsec() || isec.sh_flags & SHF_MERGE as u64 == 0 {
                continue;
            }
            let name = isec.name(self);
            let Some(parent) =
                MergedSection::get_instance(ctx_args, merged, name, &self.base.shdrs[i], cache)
            else {
                continue;
            };
            sections.regular_section_mut(i).expect("a regular section").uncompress(
                self,
                name,
                self.base.section_contents_from_shdr(&self.base.shdrs[i]),
            );
            sections.set_merge_info(i, parent);
        }
        self.sections = sections;
    }

    // Usually a section is an atomic unit of inclusion or exclusion. The linker
    // doesn't care about its contents. However, if a section is a mergeable
    // section (a section with the SHF_MERGE bit set), the linker is expected
    // to split it into smaller pieces and merge each piece with other pieces
    // from different object files. In mold, we call the atomic units of a
    // mergeable section "section fragments".
    //
    // This feature is typically used for string literals. String literals
    // are usually put into a mergeable section by the compiler. If the same
    // string literal happens to occur in two different translation units,
    // the linker merges them into a single instance of a string, so that
    // the linker's output doesn't contain duplicate string literals.
    //
    // Handling symbols in the mergeable sections is a bit tricky. Assume
    // that we have a mergeable section with the following contents and
    // symbols:
    //
    //   Hello world\0foo bar\0
    //   ^            ^
    //   .rodata      .L.str1
    //   .L.str0
    //
    // '\0' represents a NUL byte. This mergeable section contains two
    // section fragments, "Hello world" and "foo bar". The first string is
    // referred to by two symbols, .rodata and .L.str0, and the second by
    // .L.str1. .rodata is a section symbol and therefore a local symbol
    // and refers to the beginning of the section.
    //
    // In this example, there are actually two different ways to point to the
    // string "foo bar", because .rodata+12 and .L.str1+0 refer to the same
    // place in the section. This kind of "out-of-bound" reference occurs
    // only when a symbol is a section symbol. In other words, the compiler
    // may use an offset from the beginning of a section to refer to any
    // section fragment in a section, but it doesn't do so for any other types
    // of symbols.
    //
    // Section garbage collection and Identical Code Folding work on graphs
    // where sections or section fragments are vertices and relocations are
    // edges. To make it easy to handle them, we rewrite symbols and
    // relocations so that each non-absolute symbol always refers to either
    // a non-mergeable section or a section fragment.
    //
    // We do that only for SHF_ALLOC sections because GC and ICF work only
    // on memory-allocated sections. Non-memory-allocated mergeable sections
    // are not handled here for performance reasons.
    pub(crate) fn reattach_section_symbols(
        &self,
        id: ObjId,
        symbols: &SymbolEditor<'_>,
        merged: &[MergedSection<E>],
    ) {
        // Attach section fragments to symbols.
        for i in 1..self.base.elf_syms.len() {
            let esym = &self.base.elf_syms[i];
            if esym.is_abs() || esym.is_common() || esym.is_undef() {
                continue;
            }
            let sym_id = self.base.symbols[i];
            let shndx = self.shndx_from(i, esym.st_shndx());
            let Some(m) = self.merge_info(shndx) else {
                continue;
            };
            if !merged[m.parent.index()].resolved {
                continue;
            }
            let Some((frag, offset)) = m.fragment(esym.st_value()) else {
                fatal!("{self}: bad symbol value: {}", esym.st_value());
            };
            let frag = FragmentRef { section: m.parent, entry: frag };
            symbols.with_symbol(sym_id, |sym| {
                // If the symbol resolved to a definition in another file, leave it
                // alone. Overwriting it would discard the chosen definition, and since
                // this function runs on all files in parallel, it would also be a data
                // race.
                if sym.file() != Some(FileId::Obj(id)) {
                    return;
                }
                sym.set_fragment(frag);
                sym.value = offset as u64;
            });
        }
    }

    /// Reads only CREL headers to estimate fragment-symbol demand before
    /// archive extraction. This cheap upper bound avoids relocating the entire
    /// central symbol vector when actual fragment symbols are appended later.
    pub(crate) fn crel_fragment_dummy_upper_bound(&self) -> usize {
        self.base
            .shdrs
            .iter()
            .filter(|shdr| shdr.sh_type.get() == SHT_CREL)
            .filter_map(|shdr| {
                let target = self.base.shdrs.get(shdr.sh_info.get() as usize)?;
                (target.sh_flags.get() & SHF_ALLOC as u64 != 0)
                    .then(|| crel_count(self.base.section_contents_from_shdr(shdr)).unwrap_or(0))
            })
            .fold(0, usize::saturating_add)
    }

    // Redirects relocations against section symbols to new dummy symbols
    // where a section symbol plus an addend doesn't work as a target:
    //
    // - A relocation referring to a mergeable section actually refers to a
    //   fragment of the section, and fragments are placed independently.
    //
    // - Assemblers emit a branch to a static function in another section
    //   as a relocation against a section symbol plus an offset. A range
    //   extension thunk jumps to the start of a symbol, so we give such a
    //   branch a symbol at its destination and clear the addend. An addend
    //   stored in the instruction can't be cleared, so we do this only for
    //   RELA targets.
    pub(crate) fn redirect_section_relocations(
        &mut self,
        merged: &[MergedSection<E>],
    ) -> Vec<DummySymbol> {
        let mut dummies = Vec::new();

        for shndx in 0..self.sections.len() {
            let (relsec_idx, contents) = {
                let Some(isec) = self.section(shndx) else {
                    continue;
                };
                if !isec.is_alloc() {
                    continue;
                }
                let Some(relsec_idx) = isec.relsec_idx() else {
                    continue;
                };
                (relsec_idx, isec.contents())
            };

            // Rewrite a relocation table in one visit, as the in-memory
            // ElfRel array is updated in place in C++. Ordinary records live
            // in the private input mapping; decoded CREL records remain in
            // the side table.
            let relsec_idx = relsec_idx as usize;
            let mut decoded = self.decoded_crel.get_mut(relsec_idx).and_then(Option::take);
            let rels = match decoded.as_mut() {
                Some(data) => data.as_mut_slice(),
                None => {
                    let base = &self.base;
                    let range = base.section_range(&base.shdrs[relsec_idx]);
                    let mf = base.mf.expect("input relocations without a mapped file");
                    // SAFETY: this file-parallel pass exclusively owns the
                    // relocation section while this view is alive, and uses
                    // no overlapping shared slice.
                    rels_from_bytes_mut::<E>(unsafe { mf.data_mut(range) })
                }
            };

            // The section symbol, addend and dummy symbol of the last
            // relocation redirected to a fragment.
            let mut last_fragment_ref: Option<(u32, i64, u32)> = None;

            for rel in rels.iter_mut() {
                let record = *rel;
                let r_sym = record.r_sym() as usize;
                let esym = &self.base.elf_syms[r_sym];
                if esym.st_type() != STT_SECTION {
                    continue;
                }
                let sym_shndx = self.shndx_from(r_sym, esym.st_shndx());
                let dummy_idx = (self.base.elf_syms.len() + dummies.len()) as u32;

                if let Some(m) = self.merge_info(sym_shndx) {
                    debug_assert!(merged[m.parent.index()].resolved);
                    let addend = if E::IS_RELA && E::FAMILY != Family::Sh4 {
                        record.r_addend()
                    } else {
                        E::get_addend(&contents[record.r_offset() as usize..], &record)
                    };

                    // Instruction pairs such as ADRP and ADD on ARM64 refer to
                    // the same place with two relocations in a row. They can
                    // share a dummy symbol.
                    if let Some((sym, last_addend, idx)) = last_fragment_ref
                        && sym == record.r_sym()
                        && last_addend == addend
                    {
                        rel.set_r_sym(idx);
                        continue;
                    }
                    last_fragment_ref = Some((record.r_sym(), addend, dummy_idx));

                    let Some((frag, in_frag_offset)) =
                        m.fragment(esym.st_value().wrapping_add(addend as u64))
                    else {
                        fatal!("{self}: bad relocation at {}", record.r_sym());
                    };
                    let frag = FragmentRef { section: m.parent, entry: frag };
                    dummies.push(DummySymbol {
                        origin: Origin::new(OriginValue::Fragment(frag)),
                        value: (in_frag_offset - addend) as u64,
                        sym_idx: record.r_sym(),
                    });
                    rel.set_r_sym(dummy_idx);
                } else if E::NEEDS_THUNK
                    && E::IS_RELA
                    && record.is_func_call::<E>()
                    // R_PPC_PLTREL24's addend is an offset in .got2, not in the target.
                    && !(E::FAMILY == Family::Ppc32 && record.r_type() == R_PPC_PLTREL24)
                    && record.r_addend() != 0
                    && let Some((section, isec)) = self.section_with_id(sym_shndx)
                    // PPC64 ELFv1 calls refer to function descriptors in .opd,
                    // which rewrite_opd() later resolves by their addends.
                    && isec.sh_flags & SHF_EXECINSTR as u64 != 0
                {
                    dummies.push(DummySymbol {
                        origin: Origin::new(OriginValue::InputSection(section)),
                        value: esym.st_value().wrapping_add(record.r_addend() as u64),
                        sym_idx: record.r_sym(),
                    });
                    rel.set_r_sym(dummy_idx);
                    rel.set_r_addend(0);
                }
            }

            if let Some(data) = decoded {
                debug_assert!(self.decoded_crel[relsec_idx].is_none());
                self.decoded_crel[relsec_idx] = Some(data);
            }
        }

        dummies
    }

    pub fn scan_relocations(&self, ctx: &Context<E>) {
        // Scan relocations against section contents
        for isec in self.input_sections() {
            if isec.is_alive() && isec.is_alloc() {
                E::scan_relocations(ctx, isec);
            }
        }

        // Scan relocations against exception frames
        for cie in &self.cies {
            for rel in cie.rels(self) {
                let sym = &ctx.symbols[self.base.symbols[rel.r_sym() as usize]];
                // On MIPS we convert absolute pointers to PC-relative
                // ones when writing .eh_frame. See mips::rewrite_cie.
                if ctx.args.pic && !E::IS_MIPS && rel.r_type() == E::R_ABS {
                    error!(
                        "{self}: relocation {} in .eh_frame can not be used when making a position-independent output; recompile with -fPIE or -fPIC",
                        rel.type_name::<E>()
                    );
                }
                if sym.is_imported() {
                    if sym.ty() != STT_FUNC {
                        fatal!(
                            "{self}: {sym}: .eh_frame CIE record with an external data reference is not supported"
                        );
                    }
                    // A CIE refers to a personality routine, which an unwinder
                    // calls indirectly. In a position-dependent executable, the
                    // routine's address is then that of its canonical PLT entry,
                    // which starts with a landing pad for IBT and BTI.
                    sym.add_flags(if ctx.args.pic { NEEDS_PLT } else { NEEDS_CANONICAL });
                }
            }
        }
    }

    // Common symbols are used by C's tentative definitions. Tentative
    // definition is an obscure C feature which allows users to omit `extern`
    // from global variable declarations in a header file. For example, if you
    // have a tentative definition `int foo;` in a header which is included
    // into multiple translation units, `foo` will be included into multiple
    // object files, but it won't cause a duplicate symbol error. Instead,
    // the linker will merge them into a single instance of `foo`.
    //
    // If a header file contains a tentative definition `int foo;` and one of
    // the C files contains a definition with an initial value such as
    // `int foo = 5;`, then the "real" definition wins. The symbol for the
    // tentative definition will be resolved to the real definition. If there
    // is no "real" definition, the tentative definition gets the default
    // initial value 0.
    //
    // Tentative definitions are represented as "common symbols" in an object
    // file. In this function, we allocate space in .common or .tls_common
    // for remaining common symbols that were not resolved to usual defined
    // symbols in previous passes.
    pub fn convert_common_symbols(
        &mut self,
        args: &Args,
        id: ObjId,
        symbols: &mut SymbolTable,
        default_version: u16,
    ) {
        if self.num_common_symbols == 0 {
            return;
        }
        for i in self.base.first_global..self.base.elf_syms.len() {
            let esym = &self.base.elf_syms[i];
            if !esym.is_common() {
                continue;
            }
            let sym_id = self.base.symbols[i];
            let sym = &symbols[sym_id];
            if sym.file() != Some(FileId::Obj(id)) {
                if args.warn_common {
                    warn!("{self}: multiple common symbols: {sym}");
                }
                continue;
            }

            let mut shdr = ElfShdr::<E>::default();
            shdr.sh_type.set(SHT_NOBITS);
            shdr.sh_size.set(esym.st_size());
            shdr.sh_addralign.set(sym.value);
            shdr.sh_flags.set(if sym.ty() == STT_TLS {
                (SHF_ALLOC | SHF_WRITE | SHF_TLS) as u64
            } else {
                (SHF_ALLOC | SHF_WRITE) as u64
            });
            let name: &'static [u8] = if sym.ty() == STT_TLS { b".tls_common" } else { b".common" };

            self.elf_sections2.push(shdr);
            let shndx = self.num_elf_sections + self.elf_sections2.len() - 1;
            let isec = InputSection::new(self, id, shndx as u32, &shdr, BStr::new(name));
            let section = self.sections.push(isec);

            let sym = &mut symbols[sym_id];
            sym.set_input_section(section);
            sym.value = 0;
            sym.set_sym_idx(i as u32);
            sym.ver_idx = default_version;
            sym.set_weak(false);
        }
    }

    /// Whether a symbol in this object survives section garbage collection.
    pub(crate) fn is_symbol_alive(&self, ctx: &Context<E>, sym: &Symbol) -> bool {
        // A mergeable section dies when split into fragments, but its
        // symbols live on. Symbols in a section folded by ICF point to
        // its leader.
        match sym.origin() {
            OriginValue::Fragment(frag) => ctx.fragment(frag).is_alive(),
            OriginValue::InputSection(section) => {
                let isec = ctx.input_section(section);
                let is_merged = self.merge_info(isec.shndx as usize).is_some();
                isec.is_alive() || isec.is_icf_removed() || is_merged
            }
            _ if sym.is_undef() => !ctx.args.gc_sections || sym.is_gc_marked(),
            _ => true,
        }
    }

    /// Decides which symbols go to the output symbol table and sizes the
    /// file's block of `.symtab` and `.strtab`.
    pub fn plan_symtab(&self, ctx: &Context<E>, id: ObjId) -> SymtabPlan {
        let mut plan = SymtabPlan {
            output_sym_indices: vec![-1; self.base.elf_syms.len()],
            ..SymtabPlan::default()
        };
        let file_id = FileId::Obj(id);

        // Compute the size of local symbols
        if !ctx.args.discard_all && !ctx.args.strip_all && ctx.args.retain_symbols_file.is_none() {
            for i in 1..self.base.first_global.min(self.base.elf_syms.len()) {
                if self.is_discarded_comdat(i) {
                    continue;
                }
                let sym_id = self.base.symbols[i];
                let sym = &ctx.symbols[sym_id];
                if self.is_symbol_alive(ctx, sym) && should_write_to_local_symtab(ctx, sym) {
                    plan.strtab_size += sym.name().len() as u64 + 1;
                    plan.output_sym_indices[i] = plan.num_local_symtab as i32;
                    plan.num_local_symtab += 1;
                }
            }
        }

        // Compute the size of global symbols.
        for i in self.base.first_global..self.base.elf_syms.len() {
            let sym_id = self.base.symbols[i];
            let sym = &ctx.symbols[sym_id];
            // A reference to foo and a definition of foo@@VER in the same
            // file share a Symbol. With -r, emit only the selected entry.
            if sym.file() == Some(file_id)
                && (!ctx.args.relocatable || sym.sym_idx() as usize == i)
                && self.is_symbol_alive(ctx, sym)
                && (ctx.args.retain_symbols_file.is_none() || sym.is_retained())
            {
                let suffix = self.symtab_suffix(ctx, i);
                plan.strtab_size += (sym.name().len() + suffix.len() + 1) as u64;
                // Global symbols can be demoted to local symbols based on visibility,
                // version scripts etc.
                if sym.is_local(ctx) {
                    plan.output_sym_indices[i] = plan.num_local_symtab as i32;
                    plan.num_local_symtab += 1;
                } else {
                    plan.output_sym_indices[i] = plan.num_global_symtab as i32;
                    plan.num_global_symtab += 1;
                }
            }
        }
        plan
    }

    // Keep the version suffix for the next link. --wrap may have changed
    // the name preceding it.
    fn symtab_suffix(&self, ctx: &Context<E>, i: usize) -> &'static [u8] {
        if !ctx.args.relocatable {
            return b"";
        }
        let name = self.base.symbol_name_in(i);
        &name[crate::symbol::name_len(name)..]
    }

    // Returns true if any of the file's .debug_info sections contains a
    // DWARF32 debug record.
    pub fn is_dwarf32(&mut self) -> bool {
        let name = display_file(&self.base.filename, self.archive_name);
        for i in 0..self.debug_info_sections.len() {
            let shndx = self.debug_info_sections[i];
            let isec = self.section_at(shndx);
            let section_name = isec.name(self);
            if isec.sh_size < 12 {
                // The section is too short. This is a user error, but instead of
                // being nitpicky about it, we simply handle it on a garbage-in,
                // garbage-out basis.
                return true;
            }
            let mut buf = [0u8; 12];
            let input = self.base.section_contents_from_shdr(self.shdr(shndx as usize));
            isec.copy_contents_to(&name, section_name, input, &mut buf);
            // A .debug_info section contains compilation units (CUs). A 32-bit CU
            // starts with a 32-bit size field, while a 64-bit CU starts with a
            // magic number 0xffff'ffff followed by a 64-bit size field.
            //
            // Note that the size doesn't take the size field itself into
            // account, so the actual size of a 64-bit CU including the size
            // field is 12 bytes larger than the value in the size field.
            if E::read_u32(&buf) != 0xffff_ffff {
                return true;
            }
            let first_size = E::read_u64(&buf[4..]) as usize + 12;
            if first_size as u64 == isec.sh_size {
                continue;
            }
            // An input .debug_info section usually contains a single CU. However,
            // if the linker combines multiple object files using `-r`, the
            // resulting object file may have a .debug_info section with as many CUs
            // as there are in the input files. Therefore, if the first CU doesn't
            // cover the entire .debug_info section, we need to keep reading until
            // the end of the section.
            //
            // An input .debug_info section may be compressed using zlib or zstd, so
            // we need to uncompress it before accessing `isec.contents()`.
            let isec = self.sections.section_mut(shndx as usize).unwrap();
            isec.uncompress(&name, section_name, input);
            let contents = isec.contents();
            let mut p = first_size;
            while p + 12 <= contents.len() {
                if E::read_u32(&contents[p..]) != 0xffff_ffff {
                    return true;
                }
                p += E::read_u64(&contents[p + 4..]) as usize + 12;
            }
        }
        false
    }

    /// Produces this file's block of the output symbol table.
    pub fn populate_symtab(&self, ctx: &Context<E>, block: &mut SymtabBlock<'_>) {
        for i in 1..self.base.first_global.min(self.base.symbols.len()) {
            if self.base.output_sym_indices[i] >= 0 {
                block.push_local::<E>(ctx, &ctx.symbols[self.base.symbols[i]]);
            }
        }
        for i in self.base.first_global..self.base.elf_syms.len() {
            if self.base.output_sym_indices[i] >= 0 {
                let sym = &ctx.symbols[self.base.symbols[i]];
                if sym.is_local(ctx) {
                    block.push_local::<E>(ctx, sym);
                } else {
                    block.push_global(ctx, sym, &[sym.name(), self.symtab_suffix(ctx, i)]);
                }
            }
        }
    }
}

/// The layout of a file's block of the output symbol table.
#[derive(Debug, Default)]
pub struct SymtabPlan {
    pub output_sym_indices: Vec<i32>,
    pub num_local_symtab: u32,
    pub num_global_symtab: u32,
    pub strtab_size: u64,
}

impl<E: Target> InputFile<E> {
    pub fn apply_symtab_plan(&mut self, plan: SymtabPlan) {
        self.output_sym_indices = plan.output_sym_indices;
        self.num_local_symtab = plan.num_local_symtab;
        self.num_global_symtab = plan.num_global_symtab;
        self.strtab_size = plan.strtab_size;
    }
}

/// A file's or chunk's part of `.symtab`, `.strtab` and `.symtab_shndx`:
/// its local symbols, its global symbols and their names, written in
/// place. The parts of different files don't overlap, so they are
/// written in parallel.
pub struct SymtabBlock<'a> {
    locals: SymtabEntries<'a>,
    globals: SymtabEntries<'a>,
    strtab: &'a mut [u8],
    /// The offset of `strtab` within `.strtab`.
    strtab_base: u64,
    strtab_len: usize,
}

/// A run of `.symtab` entries and, if the output has the section, the
/// matching `.symtab_shndx` entries.
pub struct SymtabEntries<'a> {
    syms: &'a mut [u8],
    xindex: Option<&'a mut [u8]>,
    len: usize,
}

impl<'a> SymtabEntries<'a> {
    pub fn new(syms: &'a mut [u8], xindex: Option<&'a mut [u8]>) -> Self {
        SymtabEntries { syms, xindex, len: 0 }
    }

    fn push<E: Target>(&mut self, esym: ElfSym<E>, xindex: u32) {
        let size = size_of::<ElfSym<E>>();
        esym.write(&mut self.syms[self.len * size..(self.len + 1) * size]);
        if let Some(entries) = &mut self.xindex {
            E::write_u32(&mut entries[self.len * 4..], xindex);
        }
        self.len += 1;
    }
}

impl<'a> SymtabBlock<'a> {
    pub fn new(
        locals: SymtabEntries<'a>,
        globals: SymtabEntries<'a>,
        strtab: &'a mut [u8],
        strtab_base: u64,
    ) -> Self {
        SymtabBlock { locals, globals, strtab, strtab_base, strtab_len: 0 }
    }

    /// Adds a name made of `parts`, returning its `.strtab` offset.
    fn add_string(&mut self, parts: &[&[u8]]) -> u32 {
        let offset = self.strtab_base + self.strtab_len as u64;
        for part in parts {
            self.strtab[self.strtab_len..self.strtab_len + part.len()].copy_from_slice(part);
            self.strtab_len += part.len();
        }
        self.strtab[self.strtab_len] = 0;
        self.strtab_len += 1;
        offset as u32
    }

    pub fn push_local<E: Target>(&mut self, ctx: &Context<E>, sym: &Symbol) {
        let st_name = self.add_string(&[sym.name().as_ref()]);
        let (esym, xindex) = crate::chunks::symtab::to_output_esym(ctx, sym, st_name);
        self.locals.push::<E>(esym, xindex);
    }

    pub fn push_global<E: Target>(&mut self, ctx: &Context<E>, sym: &Symbol, name: &[&[u8]]) {
        let st_name = self.add_string(name);
        let (esym, xindex) = crate::chunks::symtab::to_output_esym(ctx, sym, st_name);
        self.globals.push::<E>(esym, xindex);
    }

    /// Adds a synthesized local symbol with a name built from `name` and
    /// `suffix`.
    pub fn push_synthetic<E: Target>(&mut self, name: &[u8], suffix: &[u8], mut esym: ElfSym<E>) {
        let st_name = self.add_string(&[name, suffix]);
        esym.set_st_name(st_name);
        self.locals.push::<E>(esym, 0);
    }

    /// Adds an ARM32 mapping symbol, an STT_NOTYPE local symbol whose name
    /// is a fixed `.strtab` entry.
    pub fn push_mapping_symbol<E: Target>(&mut self, st_name: u32, shndx: u32, addr: u64) {
        let mut esym = ElfSym::<E>::default();
        esym.set_st_name(st_name);
        esym.set_st_shndx(shndx);
        esym.set_st_value(addr);
        self.locals.push::<E>(esym, 0);
    }
}

fn should_write_to_local_symtab<E: Target>(ctx: &Context<E>, sym: &Symbol) -> bool {
    if sym.ty() == STT_SECTION {
        return false;
    }

    // Temporary local symbols such as .L.str.42 are compiler-internal
    // and numerous; a Chromium debug build contains more than two
    // million of them, adding ~180 MiB of .symtab and .strtab. They are
    // not referenced by DWARF, so we discard them by default, as lld
    // does. GNU ld keeps them unless -X is given; --discard-none
    // restores that behavior.
    //
    // Even with --discard-none, we discard temporary symbols in
    // mergeable sections. I *believe* they are excluded because (1)
    // there are too many and (2) they are merged, so their origins
    // shouldn't matter, but I don't really know the rationale. Anyway,
    // this is the behavior of the traditional linkers.
    let name: &[u8] = sym.name();
    if name.starts_with(b".L") || name == b"L0\x01" {
        if ctx.args.discard_locals {
            return false;
        }
        if let Some(isec) = sym.input_section_ref(ctx)
            && isec.sh_flags & SHF_MERGE as u64 != 0
        {
            return false;
        }
    }
    true
}

// Return the size of a pointer with the given DWARF exception header encoding.
pub(crate) fn cie_ptr_size<E: Target>(file: &ObjectFile<E>, isec: &InputSection<E>, enc: u8) -> u8 {
    match enc as u32 & 0xf {
        DW_EH_PE_absptr => E::WORD_SIZE as u8,
        DW_EH_PE_udata4 | DW_EH_PE_sdata4 => 4,
        DW_EH_PE_udata8 | DW_EH_PE_sdata8 => 8,
        _ => fatal!("{}: unsupported FDE pointer encoding: {enc}", isec.display(file)),
    }
}

/// The augmentation letter and the offset of its pointer encoding byte
/// within the CIE. The personality routine's encoding is followed by the
/// pointer itself, so we have to decode it to find the next byte.
pub(crate) fn cie_encodings<E: Target>(
    file: &ObjectFile<E>,
    isec: &InputSection<E>,
    data: &[u8],
) -> impl Iterator<Item = (u8, usize)> {
    // Skip the length, CIE ID and version fields.
    let version = data[8];
    if version != 1 && version != 3 {
        fatal!("{}: unsupported CIE version: {version}", isec.display(file));
    }
    let mut rest = &data[9..];
    let aug_len = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let aug = &rest[..aug_len];
    rest = &rest[(aug_len + 1).min(rest.len())..];

    // An empty string means raw absolute addresses. A nonempty string
    // without 'z' denotes a legacy augmentation whose layout we don't know.
    if !aug.is_empty() {
        if aug[0] != b'z' {
            fatal!("{}: unsupported CIE augmentation string: {}", isec.display(file), display(aug));
        }

        // ULEB128 and SLEB128 values have the same framing, so read_uleb
        // skips both.
        read_uleb(&mut rest); // code alignment factor
        read_uleb(&mut rest); // data alignment factor
        if version == 1 {
            rest = &rest[1..]; // return address register
        } else {
            read_uleb(&mut rest);
        }
        read_uleb(&mut rest); // augmentation data length
    }

    aug.iter().skip(1).filter_map(move |&c| {
        let offset = data.len() - rest.len();
        match c {
            b'R' | b'L' => rest = &rest[1..], // FDE or LSDA
            b'P' => rest = &rest[1 + cie_ptr_size(file, isec, rest[0]) as usize..],
            // Signal frame, AArch64 pointer authentication and memory
            // tagging have no augmentation data.
            b'S' | b'B' | b'G' => return None,
            _ => fatal!(
                "{}: unsupported CIE augmentation string: {}",
                isec.display(file),
                display(aug)
            ),
        }
        Some((c, offset))
    })
}

// We need the pointer size to remove FDEs covering an empty range
// from the output .eh_frame_hdr.
fn parse_fde_encoding<E: Target>(file: &ObjectFile<E>, isec: &InputSection<E>, data: &[u8]) -> u8 {
    let enc = cie_encodings(file, isec, data)
        .find(|&(c, _)| c == b'R')
        .map_or(DW_EH_PE_absptr as u8, |(_, i)| data[i]);

    // We support only raw absolute and PC-relative pointers.
    if enc & 0xf0 != 0 && enc as u32 & 0xf0 != DW_EH_PE_pcrel {
        fatal!("{}: unsupported FDE pointer encoding: {enc}", isec.display(file));
    }
    cie_ptr_size(file, isec, enc)
}

// Returns the byte length of the SFrame FRE block at offset `offset`:
// a 5-byte attribute header followed by a series of frame row
// entries, each of which is a start address (whose width is given by
// the attribute header), a one-byte info field and a number of
// variable-width data words encoded in that info field.
fn sframe_fre_block_size<E: Target>(data: &[u8], offset: usize) -> usize {
    let num_fres = E::read_u16(&data[offset..]) as usize;
    let addr_size = 1usize << bits(data[offset + 2] as u64, 3, 0);
    let mut p = offset + 5;
    for _ in 0..num_fres {
        let info = data[p + addr_size] as u64;
        let num_words = bits(info, 4, 1) as usize;
        let word_size = 1usize << bits(info, 6, 5);
        p += addr_size + 1 + num_words * word_size;
    }
    p - offset
}

// SharedFile represents an input .so file.
#[derive(Debug)]
pub struct SharedFile<E: Target> {
    pub base: InputFile<E>,
    pub soname: &'static [u8],
    /// The definition of .<SONAME> or .<PATH> used by --bind-by-offset.
    pub base_symbol: Option<SymbolId>,
    pub version_strings: Vec<&'static [u8]>,

    /// Explicitly versioned symbols for default-version definitions and
    /// undefined references. These are not redirected to the unversioned
    /// name by resolve_default_symver().
    pub symbols2: Vec<SymbolId>,
    pub versyms: Vec<u16>,

    // Used by symbols_at()
    sorted_syms: OnceLock<Vec<SymbolId>>,
}

impl<E: Target> fmt::Display for SharedFile<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", path_clean(&self.base.filename))
    }
}

impl<E: Target> FileInPool for SharedFile<E> {
    fn set_file_index(&mut self, index: u32) {
        self.base.file_index = index;
    }
}

impl<E: Target> SharedFile<E> {
    pub fn id(&self) -> DsoId {
        DsoId(self.base.file_index)
    }

    pub(crate) fn new(mf: &'static MappedFile, args: &Args, bins: &mut Bins<SymbolSlot>) -> Self {
        let base =
            InputFile::<E>::parse(mf, &display_file(&mf.name.to_string_lossy(), Path::new("")));
        let mut file = Self {
            base,
            soname: b"",
            base_symbol: None,
            version_strings: Vec::new(),
            symbols2: Vec::new(),
            versyms: Vec::new(),
            sorted_syms: OnceLock::new(),
        };
        file.parse(args, bins);
        file
    }

    /// The strings of the dynamic entries with the given tag, such as the
    /// DT_NEEDED libraries.
    fn dynamic_strings(&self, tag: u64) -> impl Iterator<Item = &'static [u8]> + '_ {
        self.base.find_section(SHT_DYNAMIC).into_iter().flat_map(move |idx| {
            let shdr = &self.base.shdrs[idx];
            let strtab = self.base.section_contents(shdr.sh_link.get() as usize);
            self.base
                .section_contents(idx)
                .chunks_exact(size_of::<ElfDyn<E>>())
                .map(ElfDyn::<E>::parse)
                .filter(move |entry| entry.d_tag.get() == tag)
                .map(move |entry| cstr_at(strtab, entry.d_val.get() as usize))
        })
    }

    fn get_soname(&self) -> &'static [u8] {
        if let Some(soname) = self.dynamic_strings(DT_SONAME as u64).next() {
            return soname;
        }
        let mf = self.base.mf.expect("a shared object is backed by an input mapping");
        let name = if mf.given_fullpath {
            mf.name.as_os_str()
        } else {
            mf.name.file_name().unwrap_or_default()
        };
        name.as_encoded_bytes()
    }

    // Require an explicit DT_SONAME even if the filename fallback happens
    // to match a symbol. Offset-aware links may have replaced the name
    // used for DT_NEEDED with the provider's install path.
    pub fn find_base_symbol(&self, symbols: &SymbolTable) -> Option<SymbolId> {
        self.dynamic_strings(DT_SONAME as u64).next()?;
        let id = symbols.lookup(&[b".", self.soname].concat())?;

        // A filter's symbols may resolve to definitions in another DSO.
        if self.dynamic_strings(DT_FILTER as u64).next().is_some()
            || self.dynamic_strings(DT_AUXILIARY as u64).next().is_some()
        {
            return None;
        }
        (symbols[id].file() == Some(FileId::Dso(self.id()))).then_some(id)
    }

    /// The value of GNU_PROPERTY_AARCH64_FEATURE_1_AND in this file's
    /// .note.gnu.property, or 0 if the file doesn't have the property.
    pub fn aarch64_features(&self) -> u32 {
        let mut features = 0;
        for i in 0..self.base.shdrs.len() {
            if self.base.section_name(i) == b".note.gnu.property" {
                for (ty, val) in gnu_properties::<E>(self.base.section_contents(i)) {
                    if ty == GNU_PROPERTY_AARCH64_FEATURE_1_AND {
                        features |= val;
                    }
                }
            }
        }
        features
    }

    fn parse(&mut self, args: &Args, bins: &mut Bins<SymbolSlot>) {
        let Some(symtab_idx) = self.base.find_section(SHT_DYNSYM) else {
            return;
        };
        let symtab_shdr = &self.base.shdrs[symtab_idx];
        self.base.symbol_strtab = self.base.section_contents(symtab_shdr.sh_link.get() as usize);
        self.soname = self.get_soname();
        self.version_strings = self.read_version_strings();

        // A path-qualified base must be defined at the start of .dynamic.
        // Imported bases describe dependencies, not the current DSO.
        let dynamic =
            if args.bind_by_offset && self.dynamic_strings(DT_SONAME as u64).next().is_some() {
                self.base.find_section(SHT_DYNAMIC)
            } else {
                None
            };

        // Read a symbol table.
        let esyms = records_from_bytes::<ElfSym<E>>(self.base.section_contents(symtab_idx));
        let first = symtab_shdr.sh_info.get() as usize;
        if esyms.len() < first {
            fatal!("{self}: invalid symbol table");
        }
        // Only the symbols this file exports are kept, so the table is
        // rebuilt rather than read in place.
        let num_syms = esyms.len() - first;
        self.base.elf_syms = Cow::Owned(Vec::with_capacity(num_syms));
        self.versyms.reserve(num_syms);
        // Reserve both arrays before recording the first slot. Appending
        // the rest of the symbols must not move any slots.
        self.base.symbols.reserve(num_syms);
        self.symbols2.reserve(num_syms);

        let vers: &[[u8; 2]] = match self.base.find_section(SHT_GNU_VERSYM) {
            Some(idx) => self.base.section_contents(idx).as_chunks::<2>().0,
            None => &[],
        };

        for i in first..esyms.len() {
            let esym = esyms[i];
            let mut ver = if vers.is_empty() {
                VER_NDX_GLOBAL as u16
            } else {
                E::read_u16(&vers[i]) & !(VERSYM_HIDDEN as u16)
            };

            // A version index of 0 (VER_NDX_LOCAL) is valid only for unversioned
            // undefined symbols. A symbol that's actually local to a DSO doesn't
            // appear in .dynsym in the first place, so index 0 on a defined
            // symbol is ill-formed. GNU ld briefly emitted it
            // (https://sourceware.org/bugzilla/show_bug.cgi?id=33577). We used
            // to silently ignore such symbols, which turned into confusing
            // "undefined symbol" errors down the line. Reject the file instead,
            // like lld.
            if ver as u32 == VER_NDX_LOCAL {
                if !esym.is_undef() {
                    fatal!(
                        "{self}: invalid version index 0 for defined symbol {}",
                        display(cstr_at(self.base.symbol_strtab, esym.st_name() as usize))
                    );
                }
                ver = VER_NDX_GLOBAL as u16;
            }

            // A definition whose versym is exactly VERSYM_HIDDEN | VER_NDX_GLOBAL
            // is a compatibility alias that exists only for binaries linked before
            // the library adopted symbol versioning. GNU ld creates one for
            // `.symver foo_impl, foo@`. New references must not bind to it; skip
            // it so that an unversioned reference binds to the default-versioned
            // `foo@@VERSION` definition instead. Versyms of undefined symbols
            // encode required versions, so they are exempt.
            if !vers.is_empty()
                && E::read_u16(&vers[i]) == (VERSYM_HIDDEN | VER_NDX_GLOBAL) as u16
                && !esym.is_undef()
            {
                continue;
            }

            self.base.elf_syms.to_mut().push(esym);
            // resolve_symbols only consults versyms[] for defined symbols
            // (see SharedFile::resolve_symbols), so VER_NDX_GLOBAL is fine
            // for undefined entries.
            self.versyms.push(if esym.is_undef() { VER_NDX_GLOBAL as u16 } else { ver });

            let name = cstr_at(self.base.symbol_strtab, esym.st_name() as usize);

            // Use the install path for deduplication and DT_NEEDED before
            // the driver discards DSOs with duplicate public SONAMEs.
            if let Some(idx) = dynamic
                && esym.st_shndx() as usize == idx
                && esym.st_type() == STT_NOTYPE
                && esym.st_value() == self.base.shdrs[idx].sh_addr.get()
                && let Some(path) = name.strip_prefix(b".")
                && path.starts_with(b"/")
            {
                self.soname = path;
            }

            let has_version = ver as u32 != VER_NDX_GLOBAL
                && (ver as usize) < self.version_strings.len()
                && !self.version_strings[ver as usize].is_empty();

            let versioned_key =
                || leak_bytes([name, b"@", self.version_strings[ver as usize]].concat());

            // Symbol resolution involving symbol versioning is tricky because
            // one symbol can be resolved with two different identifiers. Among
            // symbols with the same name but different versions, one of them is
            // always marked as the "default" one. This symbol is often denoted
            // with two at signs as `foo@@VERSION` and can be referred to either
            // as `foo` or `foo@VERSION`. No other symbols have two names like
            // that.
            //
            // In contrast, a versioned non-default symbol can be referred to only
            // with an explicit version suffix, e.g., `foo@VERSION`.
            //
            // Here is how we resolve versioned default symbols. We resolve `foo`
            // and `foo@VERSION` as usual, but with information to forward
            // references to `foo@VERSION` to `foo`. After name resolution, we
            // visit all symbol references to redirect `foo@VERSION` to `foo`
            // if `foo` is this file's.
            let (key, alias) = if !has_version {
                // Unversioned symbol
                (name, None)
            } else if esym.is_undef() {
                // Versioned undefined symbol
                let key = versioned_key();
                (key, Some(key))
            } else if E::read_u16(&vers[i]) & VERSYM_HIDDEN as u16 != 0 {
                // Versioned non-default symbol
                (versioned_key(), None)
            } else {
                // Versioned default symbol
                (name, Some(versioned_key()))
            };
            let slot = self.base.symbols.push_mut(SymbolId::DISCARDED_COMDAT);
            let second = self.symbols2.push_mut(SymbolId::NONE);
            bins.record(key, SymbolSlot::new(slot));
            if let Some(key) = alias {
                bins.record(key, SymbolSlot::new(second));
            }
        }

        self.base.first_global = 0;

        static COUNTER: Counter = Counter::new("dso_syms");
        COUNTER.add(self.base.elf_syms.len() as i64);
    }

    pub fn dt_needed(&self) -> impl Iterator<Item = &'static [u8]> + '_ {
        self.dynamic_strings(DT_NEEDED as u64)
    }

    pub fn dt_audit(&self) -> &'static [u8] {
        self.dynamic_strings(DT_AUDIT as u64).next().unwrap_or(b"")
    }

    // Symbol versioning is a GNU extension to the ELF file format. I don't
    // particularly like the feature as it complicates the semantics of
    // dynamic linking, but we need to support it anyway because it is
    // mandatory on glibc-based systems such as most Linux distros.
    //
    // Let me explain what symbol versioning is. Symbol versioning is a
    // mechanism to allow multiple symbols of the same name but of different
    // versions to live together in a shared object file. It's convenient if you
    // want to make an API-breaking change to some function but want to keep
    // old programs working with the newer libraries.
    //
    // With symbol versioning, dynamic symbols are resolved by a (name, version)
    // tuple instead of just by name. For example, glibc 2.35 defines two
    // different versions of `posix_spawn`, `posix_spawn` of version
    // "GLIBC_2.15" and that of version "GLIBC_2.2.5". Any executable that
    // uses `posix_spawn` is linked either to that of "GLIBC_2.15" or that of
    // "GLIBC_2.2.5".
    //
    // Versions are just strings, and no ordering is defined between them.
    // For example, "GLIBC_2.15" is not considered a newer version of
    // "GLIBC_2.2.5" or vice versa. They are considered just different.
    //
    // If a shared object file has versioned symbols, it contains a parallel
    // array for the symbol table (.gnu.version) whose elements are version
    // indices. .gnu.version_d and .gnu.version_r map the indices to version
    // strings.
    //
    // One version is considered the "default" version for each shared object.
    // If an undefined symbol `foo` is resolved to a symbol defined by the
    // shared object, it's marked so that it'll be resolved to (`foo`, the
    // default version of the library) at load-time.
    //
    // Reads .gnu.version_d and .gnu.version_r and returns a vector of
    // version names indexed by versym value. The versym index space is
    // shared between the two sections (vd_ndx for defined symbols and
    // vna_other for undefined ones), so a single vector covers both.
    fn read_version_strings(&self) -> Vec<&'static [u8]> {
        let mut vec: Vec<&'static [u8]> = Vec::new();
        let mut set = |idx: usize, name: &'static [u8]| {
            if vec.len() <= idx {
                vec.resize(idx + 1, b"");
            }
            vec[idx] = name;
        };

        if let Some(idx) = self.base.find_section(SHT_GNU_VERDEF) {
            let verdef = self.base.section_contents(idx);
            let strtab = self.base.section_contents(self.base.shdrs[idx].sh_link.get() as usize);
            let mut pos = 0;
            loop {
                let ver = ElfVerdef::<E>::parse(&verdef[pos..]);
                if u32::from(ver.vd_ndx.get()) == VER_NDX_UNSPECIFIED {
                    fatal!("{self}: symbol version too large");
                }
                let aux = ElfVerdaux::<E>::parse(&verdef[pos + ver.vd_aux.get() as usize..]);
                set(ver.vd_ndx.get() as usize, cstr_at(strtab, aux.vda_name.get() as usize));
                if ver.vd_next.get() == 0 {
                    break;
                }
                pos += ver.vd_next.get() as usize;
            }
        }

        if let Some(idx) = self.base.find_section(SHT_GNU_VERNEED) {
            let verneed = self.base.section_contents(idx);
            let strtab = self.base.section_contents(self.base.shdrs[idx].sh_link.get() as usize);
            let mut pos = 0;
            loop {
                let vn = ElfVerneed::<E>::parse(&verneed[pos..]);
                let mut aux_pos = pos + vn.vn_aux.get() as usize;
                for _ in 0..vn.vn_cnt.get() {
                    let aux = ElfVernaux::<E>::parse(&verneed[aux_pos..]);
                    let idx = (aux.vna_other.get() & !(VERSYM_HIDDEN as u16)) as usize;
                    set(idx, cstr_at(strtab, aux.vna_name.get() as usize));
                    if aux.vna_next.get() == 0 {
                        break;
                    }
                    aux_pos += aux.vna_next.get() as usize;
                }
                if vn.vn_next.get() == 0 {
                    break;
                }
                pos += vn.vn_next.get() as usize;
            }
        }
        vec
    }

    /// The symbols this file defines at the same address as `sym`.
    pub fn symbols_at(&self, ctx: &Context<E>, sym: &Symbol, id: DsoId) -> &[SymbolId] {
        let sorted = self.sorted_syms.get_or_init(|| {
            let mut syms: Vec<SymbolId> = self
                .base
                .symbols
                .iter()
                .copied()
                .filter(|&s| ctx.symbols[s].file() == Some(FileId::Dso(id)))
                .collect();
            syms.sort_unstable_by_key(|&s| (ctx.symbols[s].esym(ctx).st_value(), s));
            syms
        });
        let value = sym.esym(ctx).st_value();
        let begin = sorted.partition_point(|&s| ctx.symbols[s].esym(ctx).st_value() < value);
        let end = sorted.partition_point(|&s| ctx.symbols[s].esym(ctx).st_value() <= value);
        &sorted[begin..end]
    }

    // Infer the alignment of a DSO symbol. The alignment of a symbol in another
    // .so is not something we usually care about, but when we create a copy
    // relocation for a symbol, we need to preserve its alignment requirement.
    //
    // Symbol alignment is not explicitly represented in an ELF file. In this
    // function, we conservatively infer it from the symbol's address and its
    // section's alignment requirement.
    pub fn alignment(&self, sym: &Symbol) -> u64 {
        let shndx = self.base.elf_syms[sym.sym_idx() as usize].st_shndx() as usize;
        let shdr = &self.base.shdrs[shndx];
        let mut align = shdr.sh_addralign.get().max(1);
        if sym.value != 0 {
            align = align.min(1 << sym.value.trailing_zeros());
        }
        align
    }

    /// Whether a symbol lives in a read-only segment.
    pub fn is_readonly(&self, sym: &Symbol) -> bool {
        let data = self.base.data();
        let ehdr = record_from_bytes::<ElfEhdr<E>>(data);
        let val = self.base.elf_syms[sym.sym_idx() as usize].st_value();
        let phoff = ehdr.e_phoff.get() as usize;
        let size = size_of::<ElfPhdr<E>>();
        let phnum = ehdr.e_phnum.get() as usize;
        let phdrs = records_from_bytes::<ElfPhdr<E>>(&data[phoff..phoff + phnum * size]);
        phdrs.iter().any(|phdr| {
            (phdr.p_type() == PT_LOAD || phdr.p_type() == PT_GNU_RELRO)
                && phdr.p_flags() & PF_W == 0
                && phdr.p_vaddr() <= val
                && val < phdr.p_vaddr() + phdr.p_memsz()
        })
    }

    // Like GNU ld, include the symbol version in .symtab so that nm shows foo@VER.
    fn symtab_name(ctx: &Context<E>, sym: &Symbol) -> [&'static [u8]; 3] {
        let ver = sym.version(ctx);
        if sym.ver_idx as u32 > VER_NDX_LAST_RESERVED && !ver.is_empty() {
            [sym.name(), b"@", ver]
        } else {
            [sym.name(), b"", b""]
        }
    }

    pub fn plan_symtab(&self, ctx: &Context<E>, id: DsoId) -> SymtabPlan {
        let mut plan = SymtabPlan {
            output_sym_indices: vec![-1; self.base.elf_syms.len()],
            ..SymtabPlan::default()
        };
        // Compute the size of global symbols.
        for i in 0..self.base.symbols.len() {
            let sym_id = self.base.symbols[i];
            let sym = &ctx.symbols[sym_id];
            if sym.file() == Some(FileId::Dso(id))
                && (sym.is_imported() || sym.is_exported())
                && (ctx.args.retain_symbols_file.is_none() || sym.is_retained())
            {
                let name = Self::symtab_name(ctx, sym);
                plan.strtab_size += name.iter().map(|s| s.len() as u64).sum::<u64>() + 1;
                plan.output_sym_indices[i] = plan.num_global_symtab as i32;
                plan.num_global_symtab += 1;
            }
        }
        plan
    }

    pub fn populate_symtab(&self, ctx: &Context<E>, block: &mut SymtabBlock<'_>) {
        for (i, &sym_id) in self.base.symbols.iter().enumerate() {
            if self.base.output_sym_indices[i] >= 0 {
                let sym = &ctx.symbols[sym_id];
                block.push_global(ctx, sym, &Self::symtab_name(ctx, sym));
            }
        }
    }
}

// Symbols with higher priorities overwrite symbols with lower priorities.
// Here is the list of priorities, from the highest to the lowest.
//
//  1. Strong defined symbol
//  2. Weak defined symbol
//  3. Strong defined symbol in a DSO/archive
//  4. Weak defined symbol in a DSO/archive
//  5. Common symbol
//  6. Common symbol in an archive
//  7. Unclaimed (nonexistent) symbol
//
// Ties are broken by file priority.
//
// Note that the above priorities are based on heuristics and not on exact
// science. We tried several different orders and settled on the current
// one just because it avoids link errors in all programs we've tested.
#[inline]
fn symbol_rank_from_fields(
    is_common: bool,
    st_bind: u32,
    is_dso: bool,
    is_in_archive: bool,
) -> u64 {
    if is_common {
        debug_assert!(!is_dso);
        return if is_in_archive { 6 } else { 5 };
    }
    if is_dso || is_in_archive {
        return if st_bind == STB_WEAK { 4 } else { 3 };
    }
    if st_bind == STB_WEAK { 2 } else { 1 }
}

#[inline]
pub fn symbol_rank<R: SymbolRecord>(esym: &R, is_dso: bool, is_in_archive: bool) -> u64 {
    symbol_rank_from_fields(esym.is_common(), esym.st_bind(), is_dso, is_in_archive)
}

/// The rank used to choose a symbol definition. Ties in definition
/// strength are broken in favor of the file occurring first on the command
/// line.
#[inline]
pub fn symbol_resolution_rank<R: SymbolRecord>(
    esym: &R,
    is_dso: bool,
    is_in_archive: bool,
    priority: u32,
) -> u64 {
    (symbol_rank(esym, is_dso, is_in_archive) << 32) | priority as u64
}

/// Returns the resolution rank of a symbol that already owns a definition.
/// `Symbol` caches the defining ELF symbol's fields, so we don't need to
/// decode that record again for every competing definition.
#[inline]
pub fn resolved_symbol_rank(sym: &Symbol, is_dso: bool, is_in_archive: bool, priority: u32) -> u64 {
    (symbol_rank_from_fields(sym.is_common(), sym.st_bind(), is_dso, is_in_archive) << 32)
        | priority as u64
}

/// The files and defaults needed while editing symbols during resolution.
pub struct SymbolResolver<'a, E: Target> {
    editor: SymbolEditor<'a>,
    objs: &'a FileList<ObjectFile<E>>,
    dsos: &'a FileList<SharedFile<E>>,
    default_version: u16,
}

impl<'a, E: Target> SymbolResolver<'a, E> {
    pub fn new(
        symbols: &'a mut SymbolTable,
        objs: &'a FileList<ObjectFile<E>>,
        dsos: &'a FileList<SharedFile<E>>,
        default_version: u16,
    ) -> Self {
        SymbolResolver { editor: symbols.editor(), objs, dsos, default_version }
    }

    #[inline]
    fn with_symbol<R>(&self, id: SymbolId, f: impl FnOnce(&mut Symbol) -> R) -> R {
        self.editor.with_symbol(id, f)
    }

    #[inline]
    fn should_skip_dso(&self, id: SymbolId) -> bool {
        self.editor.should_skip_dso(id)
    }

    #[inline]
    fn current_rank(&self, sym: &Symbol) -> u64 {
        let Some(file) = sym.file() else {
            return 7 << 32;
        };
        let base = match file {
            FileId::Obj(id) => &self.objs[id.index()].base,
            FileId::Dso(id) => &self.dsos[id.index()].base,
        };
        resolved_symbol_rank(sym, file.is_dso(), !base.is_reachable(), base.priority)
    }
}

impl<E: Target> ObjectFile<E> {
    pub fn resolve_symbols(&self, resolver: &SymbolResolver<'_, E>, id: ObjId) {
        let in_archive = !self.base.is_reachable();
        for i in self.base.first_global..self.base.elf_syms.len() {
            let sym_id = self.base.symbols[i];
            self.resolve_symbol(resolver, id, i, sym_id, in_archive);
        }
    }

    /// Resolves only symbols marked to ignore DSO definitions. This is the
    /// rare hidden-symbol retry; filtering before `resolve_symbol` avoids
    /// decoding and locking every other definition, as in C++.
    pub fn resolve_skip_dso_symbols(&self, resolver: &SymbolResolver<'_, E>, id: ObjId) {
        let in_archive = !self.base.is_reachable();
        for i in self.base.first_global..self.base.elf_syms.len() {
            let sym_id = self.base.symbols[i];
            if resolver.should_skip_dso(sym_id) {
                self.resolve_symbol(resolver, id, i, sym_id, in_archive);
            }
        }
    }

    // Makes this file's i'th symbol the definition of the global symbol it
    // refers to if it is the best one seen so far.
    pub(crate) fn resolve_symbol(
        &self,
        resolver: &SymbolResolver<'_, E>,
        id: ObjId,
        i: usize,
        sym_id: SymbolId,
        in_archive: bool,
    ) {
        let esym = &self.base.elf_syms[i];
        if esym.is_undef() {
            return;
        }

        // Before sections are parsed, pre-liveness resolution treats all
        // definitions as live. The final round uses the actual section state.
        let mut origin = None;
        if !esym.is_abs() && !esym.is_common() && self.sections_parsed {
            let shndx = self.shndx_from(i, esym.st_shndx());
            let Some((section, isec)) = self.section_with_id(shndx) else {
                return;
            };
            if !isec.is_alive() {
                return;
            }
            origin = Some(section);
        }

        let rank = symbol_resolution_rank(esym, false, in_archive, self.base.priority);
        resolver.with_symbol(sym_id, |sym| {
            let current = resolver.current_rank(sym);
            let mut wins = rank < current;
            let mut value = esym.st_value();

            // As in GNU ld and lld, common symbols of the same name merge into
            // the largest one, aligned to the largest alignment among them. The
            // value of a common symbol is its alignment. Commons in unextracted
            // archive members don't merge, so that a reference extracts the first
            // member defining the symbol.
            if esym.is_common() && !in_archive && rank >> 32 == current >> 32 {
                let Some(FileId::Obj(owner)) = sym.file() else { unreachable!() };
                let size =
                    resolver.objs[owner.index()].base.elf_syms[sym.sym_idx() as usize].st_size();
                wins = esym.st_size() > size || (esym.st_size() == size && wins);
                value = value.max(sym.value);
                sym.value = value;
            }

            if wins {
                sym.set_file(FileId::Obj(id));
                match origin {
                    Some(section) => sym.set_input_section(section),
                    None => sym.clear_origin(),
                }
                sym.value = value;
                sym.set_sym_idx(i as u32);
                sym.set_esym(esym);
                sym.ver_idx = resolver.default_version;
                sym.set_weak(esym.is_weak());
                sym.set_versioned_default(false);
                sym.set_rust(self.is_rust_obj);
            }
        });
    }
}

impl<E: Target> SharedFile<E> {
    /// Resolves this shared library's definitions in place, including the
    /// forwarding aliases for default symbol versions.
    pub fn resolve_symbols(&self, resolver: &SymbolResolver<'_, E>, id: DsoId) {
        for i in 0..self.base.elf_syms.len() {
            let esym = &self.base.elf_syms[i];
            let sym_id = self.base.symbols[i];
            if esym.is_undef() {
                continue;
            }

            let rank = symbol_resolution_rank(esym, true, false, self.base.priority);
            if !resolver.should_skip_dso(sym_id) {
                resolver.with_symbol(sym_id, |sym| {
                    if rank < resolver.current_rank(sym) {
                        sym.set_file(FileId::Dso(id));
                        sym.clear_origin();
                        sym.value = esym.st_value();
                        sym.set_sym_idx(i as u32);
                        sym.set_esym(esym);
                        sym.ver_idx = self.versyms[i];
                        sym.set_weak(true);
                        sym.set_versioned_default(false);
                        sym.set_rust(false);
                    }
                });
            }

            // A symbol with the default version is a special case because,
            // unlike other symbols, the symbol can be referred to by two names,
            // `foo` and `foo@VERSION`. Here, we resolve `foo@VERSION` as a
            // proxy for `foo`. It stays one even if `foo` is not ours; see
            // resolve_default_symver().
            let alias_id = self.symbols2[i];
            if alias_id != SymbolId::NONE
                && alias_id != sym_id
                && !resolver.should_skip_dso(alias_id)
            {
                resolver.with_symbol(alias_id, |sym| {
                    if rank < resolver.current_rank(sym) {
                        sym.set_file(FileId::Dso(id));
                        sym.set_symbol_origin(sym_id);
                        sym.set_sym_idx(i as u32);
                        sym.set_esym(esym);
                        sym.set_rust(false);
                        sym.set_versioned_default(true);
                    }
                });
            }
        }
    }

    /// Makes `sym`, a proxy `foo@VERSION` for this file's `foo`, a symbol
    /// of its own. From now on this file has two symbols for the one in
    /// its symbol table, `foo` and `foo@VERSION`, as if it defined `foo`
    /// twice, once with a non-default version.
    pub fn add_default_symver(&mut self, id: SymbolId, sym: &mut Symbol) {
        let i = sym.sym_idx() as usize;
        let esym = self.base.elf_syms[i];
        sym.clear_origin();
        sym.value = esym.st_value();
        sym.set_sym_idx(self.base.symbols.len() as u32);
        sym.ver_idx = self.versyms[i];
        sym.set_weak(true);
        sym.set_versioned_default(false);

        self.base.elf_syms.to_mut().push(esym);
        self.versyms.push(self.versyms[i]);
        self.base.symbols.push(id);
        self.symbols2.push(SymbolId::NONE);
        self.symbols2[i] = SymbolId::NONE;
    }
}

/// Prints a `--trace-symbol` line for a reference or definition.
pub fn print_trace_symbol<R: SymbolRecord>(file: &dyn fmt::Display, esym: &R, sym: &Symbol) {
    if !esym.is_undef() {
        out!("trace-symbol: {file}: definition of {sym}");
    } else if esym.is_weak() {
        out!("trace-symbol: {file}: weak reference to {sym}");
    } else {
        out!("trace-symbol: {file}: reference to {sym}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    #[test]
    fn comdat_signature_survives_ownership_changes() {
        let mut table = SymbolTable::new();
        let mut group = ComdatGroupRef::new(3, SymbolId::DISCARDED_COMDAT);
        let mut bins = Bins::new();
        bins.record(b"f@V", &mut group.signature_and_owner);
        table.gather(vec![bins], 0);
        let id = table.lookup(b"f@V").unwrap();
        assert_eq!(group.new_signature(), id);
        for owner in [true, false] {
            group.set_owner(owner);
            assert_eq!(group.is_owner(), owner);
            assert_eq!(group.signature(), id);
        }
    }

    #[test]
    fn parallel_file_iteration_preserves_live_order_and_stable_storage() {
        struct File {
            index: u32,
            value: u32,
        }
        impl FileInPool for File {
            fn set_file_index(&mut self, index: u32) {
                self.index = index;
            }
        }
        let mut files = FileList::default();
        for _ in 0..17 {
            files.push(Box::new(File { index: 0, value: 0 }));
        }
        let first = &raw const files[0];
        files.retain(|file| file.index % 2 == 0);
        files.par_iter_mut().enumerate().for_each(|(i, file)| {
            assert_eq!(file.index, i as u32 * 2);
            file.value = i as u32 + 1;
        });
        assert_eq!(files.pool_len(), 17);
        assert_eq!(&raw const files[0], first);
        for (i, file) in files.pool_iter().enumerate() {
            assert_eq!(file.value, if i % 2 == 0 { i as u32 / 2 + 1 } else { 0 });
        }
    }

    #[test]
    fn crel_addend_wraps() {
        let data = [
            0x1f, // Three relocations with addends, offset scale 3.
            0x07, 0x01, 0x01, // Offset 0, symbol 1, R_X86_64_64.
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, // i64::MAX
            0x0c, 0x01, // Offset delta 8, addend delta +1.
            0x0c, 0x7f, // Offset delta 8, addend delta -1.
        ];
        let rels: Vec<_> = CrelReader::<X86_64>::new(&"test", &data)
            .map(|rel| (rel.r_offset(), rel.r_sym(), rel.r_type(), rel.r_addend()))
            .collect();
        assert_eq!(
            rels,
            [
                (0, 1, R_X86_64_64, i64::MAX),
                (8, 1, R_X86_64_64, i64::MIN),
                (16, 1, R_X86_64_64, i64::MAX),
            ]
        );
    }
}
