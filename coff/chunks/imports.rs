//! Import tables and code thunks for short import records.
//!
//! A short import library member tells us which symbol to import from
//! which DLL. It contains no machine code. We construct both the tables
//! that Windows uses to look up the symbol and any code needed to call it.
//!
//! For example, suppose foo is defined in a DLL. If foo was declared
//! __declspec(dllimport), the caller can make an indirect call through
//! __imp_foo, a slot in the import address table (IAT). Without that
//! declaration, the compiler emits a direct call to foo. We resolve foo
//! to a thunk that jumps through __imp_foo. Both kinds of call can occur
//! in one program, so every live import gets a slot, and only functions
//! referenced by their ordinary name need a thunk.

use std::sync::atomic::Ordering::Relaxed;

use hashbrown::HashMap;
use mold_common::bytes::{display, write_cstr};
use mold_common::endian::{write_ul16, write_ul32, write_ul64};
use mold_common::fatal;
use rayon::prelude::*;

use super::delay_imports::DelayImports;
use crate::arch::{Address, Target};
use crate::coff::{IMPORT_CODE, ImportObject, dll_stem};
use crate::context::Context;
use crate::input_files::{BfdImport, FileKind, ImportTableSymbol};
use crate::symbol::{SymbolId, SymbolTable};

const DESCRIPTOR_SIZE: u32 = 20;
const ORDINAL_FLAG: u64 = 1 << 63;

/// The import directory, lookup tables, IAT and strings, in a single
/// read-only chunk aligned to the size of a pointer.
#[derive(Default)]
pub struct Imports {
    tables: Tables,
}

impl Imports {
    pub fn collect<E: Target>(ctx: &Context<E>) -> (Self, DelayImports) {
        // A short import member can define both f and __imp_f. Section GC
        // can eliminate references to either name independently. Only a
        // reference to f itself needs a code thunk in addition to the slot.
        let mut regular = vec![];
        let mut table_symbols = vec![];
        let mut delays = vec![];
        let live = |id| !ctx.args.gc || ctx.symbols[id].referenced.load(Relaxed);
        // Resolve the DLL name of a GNU-style import through its head
        // and name objects, which are not live themselves.
        let mut dll_names: HashMap<&[u8], &[u8]> = HashMap::new();
        let mut head_dll: HashMap<&[u8], &[u8]> = HashMap::new();
        for file in &ctx.files {
            if let FileKind::BfdImport(_, BfdImport::Name { name, dll }) = file.kind {
                dll_names.insert(name, dll);
            }
        }
        for file in &ctx.files {
            if let FileKind::BfdImport(_, BfdImport::Head { name, iname }) = file.kind
                && let Some(&dll) = dll_names.get(iname)
            {
                head_dll.insert(name, dll);
            }
        }
        for file in ctx.files.iter().filter(|f| f.alive) {
            match file.kind {
                FileKind::ImportTable(_, symbol) => {
                    let id = file.symbols[0];
                    if live(id) {
                        table_symbols.push((id, symbol));
                    }
                }
                FileKind::Import(obj) => {
                    // Resolution has already rejected duplicate definitions.
                    // Every selected short import supplies its own IAT slot.
                    let iat = file.symbols[0];
                    let direct = file.symbols.get(1).copied().filter(|&id| live(id));
                    if !live(iat) && direct.is_none() {
                        continue;
                    }
                    let delayed = file.is_delayed(&ctx.args);
                    if delayed && obj.ty != IMPORT_CODE {
                        fatal!(
                            "cannot delay-load {}: {} is a data import",
                            display(obj.dll),
                            display(obj.name)
                        );
                    }
                    let imports = if delayed { &mut delays } else { &mut regular };
                    imports.push(Import::new(obj, iat, direct));
                }
                FileKind::BfdImport(
                    _,
                    BfdImport::Symbol { head, name, import_name, hint, code },
                ) => {
                    let iat = file.symbols[0];
                    let direct = if code {
                        file.symbols.get(1).copied().filter(|&id| live(id))
                    } else {
                        None
                    };
                    if !live(iat) && direct.is_none() {
                        continue;
                    }
                    let Some(&dll) = head_dll.get(head) else {
                        fatal!(
                            "cannot determine the DLL name for the GNU import {} \
                             (missing its head or name object in the import library)",
                            display(name)
                        );
                    };
                    regular.push(Import { dll, name: import_name, hint, code, iat, direct });
                }
                _ => (),
            }
        }
        let mut imports = Imports::new(&regular, &table_symbols);
        let mut delay = DelayImports::new::<E>(&delays, ctx.args.delay_unload);
        if ctx.args.guard_cf {
            imports.align_thunks();
            delay.align_thunks();
        }

        (imports, delay)
    }

    pub(super) fn new(files: &[Import], symbols: &[(SymbolId, ImportTableSymbol)]) -> Self {
        Self { tables: Tables::new(files, symbols, DESCRIPTOR_SIZE, false) }
    }

    pub fn size(&self) -> u32 {
        self.tables.size
    }

    pub fn directory(&self) -> (u32, u32) {
        (0, if self.tables.dlls.is_empty() { 0 } else { self.tables.directory_size })
    }

    pub fn iat(&self) -> (u32, u32) {
        (self.tables.iat, self.tables.table_size)
    }

    fn align_thunks(&mut self) {
        self.tables.align_thunks = true;
    }

    pub fn assign_addresses<E: Target>(
        &self,
        symbols: &mut SymbolTable,
        data: Address,
        text: Address,
    ) {
        self.tables.assign_addresses::<E>(symbols, data, text);
    }

    pub fn thunk_size<E: Target>(&self) -> u32 {
        self.tables.thunk_size::<E>()
    }

    pub fn write_thunks<E: Target>(&self, buf: &mut [u8], thunk_rva: u32, idata_rva: u32) {
        self.tables.write_thunks::<E>(buf, thunk_rva, idata_rva);
    }

    pub fn write(&self, buf: &mut [u8], rva: u32) {
        let t = &self.tables;
        t.write_names(buf, rva);

        // Each IMAGE_IMPORT_DESCRIPTOR points to the DLL name and its
        // two parallel arrays. The timestamp and forwarder chain stay 0
        // because we leave binding to the loader.
        for (dll, desc) in t.dlls.iter().zip(buf.chunks_mut(DESCRIPTOR_SIZE as usize)) {
            write_ul32(desc, rva + t.lookup + dll.first);
            write_ul32(&mut desc[12..], rva + dll.name_offset);
            write_ul32(&mut desc[16..], rva + t.iat + dll.first);
        }
        // The loader replaces these copies of the lookup table entries
        // with the imported addresses when it loads the image.
        buf.copy_within(t.lookup as usize..t.iat as usize, t.iat as usize);
    }
}

/// An import library member defines __imp_f and optionally f.
/// A direct call to f needs an IAT slot even when all references to
/// __imp_f were discarded. A live .giats$y can still name this slot.
#[derive(Clone, Copy)]
pub(super) struct Import {
    dll: &'static [u8],
    name: &'static [u8],
    hint: u16,
    code: bool,
    pub iat: SymbolId,
    direct: Option<SymbolId>,
}

impl Import {
    fn new(obj: ImportObject<'static>, iat: SymbolId, direct: Option<SymbolId>) -> Self {
        Self {
            dll: obj.dll,
            name: obj.import_name,
            hint: obj.hint,
            code: obj.ty == IMPORT_CODE,
            iat,
            direct,
        }
    }
}

pub(super) struct Dll {
    name: &'static [u8],
    imports: Vec<Import>,
    pub name_offset: u32,
    /// Byte offset in either the lookup or address table.
    pub first: u32,
}

impl Dll {
    pub fn terminator(&self) -> u32 {
        self.first + 8 * self.imports.len() as u32
    }

    /// Offsets of the non-null entries in this DLL's address table.
    pub fn slots(&self) -> impl Iterator<Item = u32> + '_ {
        (self.first..self.terminator()).step_by(8)
    }
}

/// An ordinary import and a delay import have the same lookup entries,
/// DLL names, hint/name records and call thunks. Delay imports have larger
/// descriptors and keep their IAT in a separate writable chunk.
///
/// The first pass assigns offsets within the chunk. For example, importing
/// two symbols from A.dll and one from B.dll gives the following layout.
///
/// ```text
///    descriptors     A.dll       B.dll      null
///    lookup table    a1  a2  0   b1  0
///    IAT             a1  a2  0   b1  0      (separate for delay imports)
///    strings         hint/name records and DLL names
/// ```
///
/// The second pass knows the base RVA. It writes the final descriptors
/// and fills each lookup entry with a hint/name RVA or an ordinal.
#[derive(Default)]
pub(super) struct Tables {
    pub dlls: Vec<Dll>,
    pub directory_size: u32,
    pub lookup: u32,
    pub iat: u32,
    pub table_size: u32,
    pub size: u32,
    /// Symbols for explicitly referenced descriptors and terminators.
    table_symbols: Vec<(SymbolId, u32)>,
    /// Direct-call symbols, in code order, with their target IAT slots.
    thunks: Vec<(SymbolId, u32)>,
    pub align_thunks: bool,
}

pub(super) fn checked_size(size: u64) -> u32 {
    u32::try_from(size).unwrap_or_else(|_| fatal!("import tables exceed 4 GiB"))
}

impl Tables {
    pub(super) fn new(
        files: &[Import],
        symbols: &[(SymbolId, ImportTableSymbol)],
        descriptor_size: u32,
        delay: bool,
    ) -> Self {
        if files.is_empty() && symbols.is_empty() {
            return Self::default();
        }

        // The DLL order affects the order in which their initialization
        // functions run. Keep the order of first appearance on the command
        // line. The caller visits the live files in input order.
        let mut indices = HashMap::new();
        let mut dlls = Vec::<Dll>::new();
        let mut add = |name: &'static [u8], import| {
            // Consecutive imports in a library normally name the same DLL.
            if let Some(sym) = import
                && let Some(dll) = dlls.last_mut()
                && dll.name.eq_ignore_ascii_case(name)
            {
                dll.imports.push(sym);
                return;
            }
            let idx = *indices.entry(name.to_ascii_lowercase()).or_insert_with(|| {
                let idx = dlls.len();
                dlls.push(Dll { name, imports: Vec::new(), name_offset: 0, first: 0 });
                idx
            });
            if let Some(sym) = import {
                dlls[idx].imports.push(sym);
            }
        };
        for &import in files {
            add(import.dll, Some(import));
        }
        // A reference to the descriptor itself can keep a DLL's entry
        // even when its lookup and address tables contain only a zero.
        for &(_, symbol) in symbols {
            if let ImportTableSymbol::Descriptor(name) = symbol {
                add(name, None);
            }
        }

        // Reserve a null descriptor after the last DLL and a null pointer
        // after each DLL's last lookup and address entry.
        let directory_size = checked_size(u64::from(descriptor_size) * (dlls.len() as u64 + 1));
        let lookup = checked_size(u64::from(directory_size).next_multiple_of(8));
        let lookup_size = checked_size(8 * (files.len() as u64 + dlls.len() as u64));
        let end = u64::from(lookup) + u64::from(lookup_size);
        let iat = if delay { 0 } else { checked_size(end) };
        let mut pos = 0;
        for dll in &mut dlls {
            dll.first = pos;
            pos = dll.terminator() + 8;
        }
        debug_assert_eq!(pos, lookup_size);

        let mut tables =
            Self { dlls, directory_size, lookup, iat, table_size: lookup_size, ..Self::default() };
        if !symbols.is_empty() {
            tables.assign_table_symbols(symbols, &indices);
        }

        let mut strings = if delay { end } else { end + u64::from(tables.table_size) };
        checked_size(strings);
        for dll in &mut tables.dlls {
            let mut pos = dll.first;
            // The spelling in the DLL can differ from the symbol in the
            // importing object. Preserve input order for equal names.
            dll.imports.par_sort_by_key(|s| (s.name, s.hint));
            for sym in &dll.imports {
                if sym.code
                    && let Some(id) = sym.direct
                {
                    tables.thunks.push((id, pos));
                }
                pos += 8;

                // Ordinals are stored directly in the lookup table.
                // Each name record consists of a 16-bit hint, a string
                // with a terminating null, and padding to an even offset.
                if !sym.name.is_empty() {
                    strings += (sym.name.len() as u64 + 3).next_multiple_of(2);
                }
            }
            dll.name_offset = checked_size(strings);
            strings += (dll.name.len() as u64 + 1).next_multiple_of(2);
        }
        tables.size = checked_size(strings);
        tables
    }

    // Clients can refer to any of the three symbols that an import
    // library defines for the directory and the two terminators. Resolve
    // them to the same entries that the loader will see. Delay imports
    // have a separate directory and do not define these symbols.
    fn assign_table_symbols(
        &mut self,
        symbols: &[(SymbolId, ImportTableSymbol)],
        indices: &HashMap<Vec<u8>, usize>,
    ) {
        let mut terminators = HashMap::new();
        for dll in &self.dlls {
            let stem = dll_stem(dll.name).to_ascii_lowercase();
            terminators.entry(stem).or_insert(dll.terminator());
        }
        for &(id, symbol) in symbols {
            let offset = match symbol {
                ImportTableSymbol::Descriptor(name) => {
                    indices[&name.to_ascii_lowercase()] as u32 * DESCRIPTOR_SIZE
                }
                ImportTableSymbol::NullDescriptor => self.directory_size - DESCRIPTOR_SIZE,
                ImportTableSymbol::NullThunk(stem) => {
                    // A reference to a terminator alone needs an IAT
                    // slot but does not force a DLL descriptor.
                    let slot = *terminators.entry(stem.to_ascii_lowercase()).or_insert_with(|| {
                        let slot = self.table_size;
                        self.table_size = checked_size(u64::from(slot) + 8);
                        slot
                    });
                    checked_size(u64::from(self.iat) + u64::from(slot))
                }
            };
            self.table_symbols.push((id, offset));
        }
    }

    pub fn slots(&self) -> impl Iterator<Item = (u32, &Import)> {
        self.dlls.iter().flat_map(|dll| dll.slots().zip(&dll.imports))
    }

    fn stride<E: Target>(&self) -> u32 {
        // With Control Flow Guard, align each potential indirect call
        // target to 16 bytes so the loader can mark it individually.
        if self.align_thunks {
            E::IMPORT_THUNK_SIZE.next_multiple_of(16)
        } else {
            E::IMPORT_THUNK_SIZE
        }
    }

    pub fn assign_addresses<E: Target>(
        &self,
        symbols: &mut SymbolTable,
        data: Address,
        text: Address,
    ) {
        for &(id, offset) in &self.table_symbols {
            symbols[id].addr = Some(data.plus(offset));
        }
        for (slot, import) in self.slots() {
            let addr = data.plus(self.iat + slot);
            symbols[import.iat].addr = Some(addr);
            // IMPORT_CONST defines two names for the same slot.
            if !import.code
                && let Some(id) = import.direct
            {
                symbols[id].addr = Some(addr);
            }
        }
        let stride = self.stride::<E>();
        for (i, &(id, _)) in self.thunks.iter().enumerate() {
            symbols[id].addr = Some(text.plus(i as u32 * stride));
        }
    }

    pub fn thunk_size<E: Target>(&self) -> u32 {
        checked_size(self.thunks.len() as u64 * u64::from(self.stride::<E>()))
    }

    pub fn write_thunks<E: Target>(&self, buf: &mut [u8], thunk_rva: u32, data_rva: u32) {
        let size = self.stride::<E>();
        for (i, (&(_, offset), out)) in
            self.thunks.iter().zip(buf.chunks_mut(size as usize)).enumerate()
        {
            E::write_import_thunk(out, thunk_rva + i as u32 * size, data_rva + self.iat + offset);
            out[E::IMPORT_THUNK_SIZE as usize..].fill(E::PADDING);
        }
    }

    /// Write the lookup entries and strings common to both formats.
    /// Clearing the chunk also initializes the terminators and the
    /// unused fields of the descriptors, which the caller fills next.
    pub fn write_names(&self, buf: &mut [u8], rva: u32) {
        let buf = &mut buf[..self.size as usize];
        buf.fill(0);
        let mut strings = (self.lookup.max(self.iat) + self.table_size) as usize;
        for dll in &self.dlls {
            let mut off = (self.lookup + dll.first) as usize;
            for sym in &dll.imports {
                // The high bit selects an ordinal import. Otherwise the
                // loader uses the hint as a fast path into the DLL's
                // export name table and searches by name on a mismatch.
                let entry = if sym.name.is_empty() {
                    ORDINAL_FLAG | u64::from(sym.hint)
                } else {
                    let addr = rva + strings as u32;
                    write_ul16(&mut buf[strings..], sym.hint);
                    strings += 2;
                    strings += write_cstr(&mut buf[strings..], sym.name);
                    strings = strings.next_multiple_of(2);
                    u64::from(addr)
                };
                write_ul64(&mut buf[off..], entry);
                off += 8;
            }
            debug_assert_eq!(strings, dll.name_offset as usize);
            strings += write_cstr(&mut buf[strings..], dll.name);
            strings = strings.next_multiple_of(2);
        }
        debug_assert_eq!(strings, buf.len());
    }
}

#[cfg(test)]
pub(super) fn test_import(
    dll: &'static [u8],
    name: &'static [u8],
    hint: u16,
) -> ImportObject<'static> {
    ImportObject {
        machine: crate::coff::IMAGE_FILE_MACHINE_AMD64,
        name,
        dll,
        import_name: name,
        ty: IMPORT_CODE,
        name_type: crate::coff::IMPORT_NAME,
        hint,
    }
}

#[cfg(test)]
impl Import {
    pub(super) fn test(
        symbols: &mut SymbolTable,
        obj: ImportObject<'static>,
        direct: bool,
    ) -> Self {
        let iat = symbols.intern(&[b"__imp_".as_slice(), obj.name].concat());
        let direct = direct.then(|| symbols.intern(obj.name));
        Self::new(obj, iat, direct)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;
    use crate::coff::{IMPORT_DATA, IMPORT_ORDINAL};
    use mold_common::bytes::cstr_at;
    use mold_common::endian::{read_il32, read_ul16, read_ul32, read_ul64};

    #[test]
    fn no_imports() {
        let imports = Imports::new(&[], &[]);
        assert_eq!(imports.size(), 0);
        assert_eq!(imports.directory(), (0, 0));
        assert_eq!(imports.iat(), (0, 0));
        assert_eq!(imports.thunk_size::<X86_64>(), 0);
        imports.write(&mut [], 0);
    }

    #[test]
    fn standalone_terminators() {
        // These two symbols can be pulled in without any DLLs. There
        // are still 20 and 8 zero bytes at their respective addresses.
        let mut table = SymbolTable::new();
        let desc_id = table.intern(b"__NULL_IMPORT_DESCRIPTOR");
        let slot_id = table.intern(b"\x7fprovider_NULL_THUNK_DATA");
        let symbols = [
            (desc_id, ImportTableSymbol::NullDescriptor),
            (slot_id, ImportTableSymbol::NullThunk(b"provider")),
        ];
        let imports = Imports::new(&[], &symbols);
        let mut bytes = vec![0xff; imports.size() as usize];
        imports.write(&mut bytes, 0x2000);
        imports.assign_addresses::<X86_64>(&mut table, Address::default(), Address::default());
        let desc = table[desc_id].addr.unwrap().offset as usize;
        let slot = table[slot_id].addr.unwrap().offset as usize;
        assert_eq!(imports.directory(), (0, 0));
        assert_eq!(imports.iat(), (slot as u32, 8));
        assert_eq!(&bytes[desc..desc + 20], &[0; 20]);
        assert_eq!(&bytes[slot..slot + 8], &[0; 8]);
    }

    #[test]
    fn aligned_thunks() {
        let mut table = SymbolTable::new();
        let f = Import::test(&mut table, test_import(b"a.dll", b"f", 0), true);
        let g = Import::test(&mut table, test_import(b"a.dll", b"g", 0), true);
        let mut imports = Imports::new(&[f, g], &[]);
        imports.align_thunks();
        imports.assign_addresses::<X86_64>(&mut table, Address::default(), Address::default());
        assert_eq!(imports.thunk_size::<X86_64>(), 32);
        assert_eq!(table[g.direct.unwrap()].addr.unwrap().offset, 16);
        let mut text = [0; 32];
        imports.write_thunks::<X86_64>(&mut text, 0x1000, 0x2000);
        assert_eq!(&text[6..16], &[0xcc; 10]);
        assert_eq!(&text[16..18], &[0xff, 0x25]);
        let slot = table[g.iat].addr.unwrap().offset;
        assert_eq!(0x1016 + read_il32(&text[18..]), 0x2000 + slot as i32);
    }

    #[test]
    fn constant_import() {
        // A constant import defines both f and __imp_f at the same slot.
        let mut table = SymbolTable::new();
        let mut obj = test_import(b"a.dll", b"f", 0);
        obj.ty = crate::coff::IMPORT_CONST;
        let f = Import::test(&mut table, obj, true);
        let imports = Imports::new(&[f], &[]);
        let data = Address { rva: 0x2010, section: 2, offset: 16 };
        imports.assign_addresses::<X86_64>(&mut table, data, Address::default());
        assert_eq!(table[f.iat].addr, Some(data.plus(imports.iat().0)));
        assert_eq!(table[f.direct.unwrap()].addr, table[f.iat].addr);
        assert_eq!(imports.thunk_size::<X86_64>(), 0);
    }

    #[test]
    fn import_tables() {
        let mut ordinal = test_import(b"z.dll", b"foo", 1024);
        ordinal.name_type = IMPORT_ORDINAL;
        ordinal.import_name = b"";
        let mut data = test_import(b"other.dll", b"bytes", 33);
        data.ty = IMPORT_DATA;
        let mut alias = test_import(b"Z.DLL", b"alias", 7);
        alias.import_name = b"target";
        let mut table = SymbolTable::new();
        let alias = Import::test(&mut table, alias, false);
        let data = Import::test(&mut table, data, false);
        let ordinal = Import::test(&mut table, ordinal, true);
        let imports = Imports::new(&[alias, data, ordinal], &[]);
        let rva = 0x2000;
        let mut buf = vec![0xff; imports.size() as usize];
        imports.write(&mut buf, rva);

        // Two directories and a terminator. The first live member of z.dll
        // precedes other.dll and determines the casing of its name.
        let offset = |i| (read_ul32(&buf[i..]) - rva) as usize;
        assert_eq!(imports.directory(), (0, 60));
        assert_eq!(cstr_at(&buf, offset(12)), b"Z.DLL");
        assert_eq!(cstr_at(&buf, offset(32)), b"other.dll");
        assert_eq!(&buf[40..64], &[0; 24]);

        // The lookup and address tables are identical until load time.
        assert_eq!(imports.iat(), (104, 40));
        assert_eq!((offset(0), offset(20)), (64, 88));
        assert_eq!((offset(16), offset(36)), (104, 128));
        assert_eq!(&buf[64..104], &buf[104..144]);
        assert_eq!(read_ul64(&buf[104..]), ORDINAL_FLAG | 1024);
        assert_eq!(read_ul16(&buf[offset(112)..]), 7);
        assert_eq!(cstr_at(&buf, offset(112) + 2), b"target");
        assert_eq!(read_ul64(&buf[120..]), 0);
        assert_eq!(read_ul16(&buf[offset(128)..]), 33);
        assert_eq!(cstr_at(&buf, offset(128) + 2), b"bytes");
        assert_eq!(read_ul64(&buf[136..]), 0);

        // Only the directly called function needs a thunk. Test a jump
        // with a negative displacement from .text to its IAT slot.
        imports.assign_addresses::<X86_64>(&mut table, Address::default(), Address::default());
        let offset = |id: SymbolId| table[id].addr.unwrap().offset;
        assert_eq!(offset(ordinal.iat), 104);
        assert_eq!(offset(alias.iat), 112);
        assert_eq!(offset(data.iat), 128);
        assert_eq!(offset(ordinal.direct.unwrap()), 0);
        assert_eq!(imports.thunk_size::<X86_64>(), 6);
        let mut thunk = [0; 6];
        imports.write_thunks::<X86_64>(&mut thunk, 0x4000, rva);
        assert_eq!(&thunk[..2], &[0xff, 0x25]);
        assert_eq!(0x4006 + read_il32(&thunk[2..]), 0x2000 + 104);

        let mut other = vec![0; buf.len()];
        Imports::new(&[alias, ordinal, data], &[]).write(&mut other, rva);
        assert_eq!(buf, other);
    }
}
