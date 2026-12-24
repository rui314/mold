//! Input files. Reading a symbol table and extracting a member are
//! distinct steps. We can read all the symbol tables in parallel, even
//! for a link in which very few archive members are ultimately used.

use std::fs::File;
use std::path::Path;
use std::{fmt, io};

use mold_common::archive_file;
use mold_common::bytes::{cstr_at, display, os_str, split_once};
use mold_common::fatal;
use mold_common::mapped_file::read_contents;
use mold_common::mem::leak_bytes;
use mold_common::symbol_map::Bins;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::coff::*;
use crate::input_sections::{InputSection, SectionMap};
use crate::symbol::{Definition, Global, Kind, NamedSymbol, SymbolId};
use crate::{lto, repro};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FileId(pub u32);

impl FileId {
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// Split a file-indexed table into disjoint entries for selected objects.
/// The IDs are in increasing order, so a single iterator can supply
/// the mutable references without visiting the intervening entries.
/// As with ELF's FileList, give Rayon only the live entries to divide up.
pub fn par_objects_mut<'a, T: Send>(
    ids: &[FileId],
    entries: &'a mut [T],
) -> impl IndexedParallelIterator<Item = (FileId, &'a mut T)> {
    let mut jobs = Vec::with_capacity(ids.len());
    let mut entries = entries.iter_mut();
    let mut next = 0;
    for &id in ids {
        jobs.push((id, entries.nth(id.index() - next).unwrap()));
        next = id.index() + 1;
    }
    jobs.into_par_iter()
}

#[derive(Clone, Copy)]
pub struct Input {
    pub name: &'static [u8],
    pub archive: Option<&'static [u8]>,
    pub data: &'static [u8],
}

pub fn read(path: &Path) -> io::Result<&'static [u8]> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    Ok(read_contents(&file, &metadata, path))
}

pub fn must_read(path: &Path) -> &'static [u8] {
    read(path).unwrap_or_else(|e| fatal!("cannot open {}: {e}", path.display()))
}

impl Input {
    pub fn open(path: &Path) -> io::Result<Self> {
        let data = read(path)?;
        repro::record(path, data);
        let name = leak_bytes(path.as_os_str().as_encoded_bytes().to_vec());
        Ok(Self { name, archive: None, data })
    }

    pub fn path(&self) -> &'static Path {
        Path::new(os_str(self.name))
    }

    /// The header of a thin archive member has the file name but not
    /// the contents. Open it in the worker that will parse the object.
    pub fn members(self) -> impl IndexedParallelIterator<Item = Self> {
        let thin = self.data.starts_with(b"!<thin>\n");
        let path = self.path();
        let members: Vec<_> = archive_file::members(path, self.data).collect();
        members.into_par_iter().map(move |m| {
            let archive = Some(self.name);
            if thin {
                let path = if repro::replaying() {
                    let name = crate::cmdline::host_path(m.name);
                    repro::rooted(&name).unwrap_or_else(|| {
                        mold_common::path::clean_path(&path.with_file_name(&name))
                    })
                } else {
                    path.with_file_name(os_str(m.name))
                };
                let file = Self::open(&path)
                    .unwrap_or_else(|e| fatal!("cannot open {}: {e}", path.display()));
                Self { archive, ..file }
            } else {
                Self { name: m.name, archive, data: m.data }
            }
        })
    }
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(archive) = self.archive {
            write!(f, "{}({})", display(archive), display(self.name))
        } else {
            write!(f, "{}", display(self.name))
        }
    }
}

#[derive(Clone, Copy)]
pub enum FileKind {
    Object(CoffObject<'static>),
    Import(ImportObject<'static>),
    ImportTable(u16, ImportTableSymbol),
    /// A GNU ld (BFD) style import library member. MinGW import
    /// libraries are not made of short import records like MSVC
    /// libraries. They contain ordinary objects: a head object defining
    /// `_head_...` in .idata$2, one object per imported symbol defining
    /// `__imp_<sym>` in .idata$5 (and a thunk or `__nm_<sym>`), and an
    /// object defining `..._iname` in .idata$7 holding the DLL name.
    /// We recognize these shapes and treat them like short imports.
    BfdImport(u16, BfdImport),
    Bitcode(&'static [u8]),
    Resource,
    ResourceObject(CoffObject<'static>),
}

#[derive(Clone, Copy)]
pub enum BfdImport {
    /// The .idata$2 descriptor object. `iname` is the undefined symbol
    /// that the companion Name object defines.
    Head { name: &'static [u8], iname: &'static [u8] },
    /// One imported symbol. `head` is the undefined `_head_...` symbol
    /// of the companion Head object, which leads to the DLL name.
    /// `import_name` is the name looked up in the DLL, which can
    /// differ from `name` (the symbol defined by the thunk) by a
    /// leading underscore.
    Symbol {
        head: &'static [u8],
        name: &'static [u8],
        import_name: &'static [u8],
        hint: u16,
        code: bool,
    },
    /// The object holding the DLL name in .idata$7.
    Name { name: &'static [u8], dll: &'static [u8] },
}

/// The three ordinary COFF members that accompany the short imports in
/// an import library. Their definitions name parts of the tables we build.
#[derive(Clone, Copy)]
pub enum ImportTableSymbol {
    Descriptor(&'static [u8]), // DLL name
    NullDescriptor,
    NullThunk(&'static [u8]), // DLL name without the extension
}

pub struct InputFile {
    pub input: Input,
    pub kind: FileKind,
    pub alive: bool,
    pub features: u32,
    pub num_common_symbols: u32,
    /// LTO replaces a group of bitcode files with native objects.
    pub replaced: bool,
    pub directives: &'static [u8],
    pub globals: Vec<Global>,
    /// Indexed by the original COFF symbol number, including aux slots.
    /// Imports and bitcode use consecutive indices starting at zero.
    pub symbols: Vec<SymbolId>,
    pub section_map: SectionMap,
    pub sections: Vec<InputSection>,
}

impl InputFile {
    #[cfg(test)]
    pub fn parse<E: Target>(input: Input, whole: bool) -> Result<Self, String> {
        let mut file = Self::parse_headers(input, whole)?.expect("expected an object file");
        file.register_global_symbols::<E>(FileId(0), &mut Bins::new())?;
        Ok(file)
    }

    pub fn parse_headers(input: Input, whole_archive: bool) -> Result<Option<Self>, String> {
        let mut directives: &[u8] = &[];
        let kind = match get_file_type(input.data) {
            FileType::Object => {
                let obj = CoffObject::parse_headers(input.data)?;
                // Ordinary objects usually start with .text. Rule them
                // out before searching all sections for a resource tree.
                if obj
                    .sections
                    .iter()
                    .all(|s| s.name.starts_with(b".rsrc$") || s.name.starts_with(b".debug"))
                    && obj.sections.iter().any(|s| &s.name == b".rsrc$01")
                {
                    obj.symbols.check_aux_records()?;
                    FileKind::ResourceObject(obj)
                } else {
                    for hdr in obj.sections {
                        if &hdr.name == b".drectve" {
                            directives = obj.section_data(hdr)?;
                        }
                    }
                    FileKind::Object(obj)
                }
            }
            FileType::Import => FileKind::Import(ImportObject::parse(input.data)?),
            // The target triple comes from the bitcode symbol table.
            FileType::Bitcode => FileKind::Bitcode(&[]),
            FileType::Resource => FileKind::Resource,
            // Members for other tools cannot satisfy references.
            // Diagnose them only for explicit inputs and /wholearchive.
            _ if input.archive.is_some() && !whole_archive => return Ok(None),
            _ => return Err("unknown file type (expected a COFF object or archive)".into()),
        };

        Ok(Some(Self {
            input,
            kind,
            alive: input.archive.is_none() || whole_archive,
            replaced: false,
            features: 0,
            num_common_symbols: 0,
            directives,
            globals: vec![],
            symbols: vec![],
            section_map: SectionMap::default(),
            sections: vec![],
        }))
    }

    /// Collect the private weak references that need their own slots
    /// after the public names have been interned.
    pub fn register_global_symbols<'a, E: Target>(
        &'a mut self,
        id: FileId,
        bins: &mut Bins<&'a mut SymbolId>,
    ) -> Result<Vec<Definition>, String> {
        let mut names = Vec::new();
        match self.kind {
            FileKind::Object(obj) => {
                // An import library contains ordinary COFF objects as well
                // as short imports. Identify them before registering any
                // names, since only the descriptor's definition survives.
                self.read_symbols(obj)?;
                if let Some((name, symbol)) = Self::import_table_symbol(obj, &self.globals) {
                    self.kind = FileKind::ImportTable(obj.machine, symbol);
                    self.globals.clear();
                    self.symbols.clear();
                    names.push(NamedSymbol { name, kind: Kind::Import(false) });
                } else if let Some(bfd) = Self::bfd_import_symbol(obj, &self.globals) {
                    self.kind = FileKind::BfdImport(obj.machine, bfd);
                    self.globals.clear();
                    self.symbols.clear();
                    match bfd {
                        BfdImport::Symbol { name, code, .. } => {
                            let imp = leak_bytes([b"__imp_".as_slice(), name].concat());
                            names.push(NamedSymbol { name: imp, kind: Kind::Import(false) });
                            if code {
                                names.push(NamedSymbol { name, kind: Kind::Import(true) });
                            }
                        }
                        BfdImport::Head { name, .. } | BfdImport::Name { name, .. } => {
                            names.push(NamedSymbol { name, kind: Kind::Import(false) });
                        }
                    }
                }
            }
            FileKind::Import(imp) => {
                let name = leak_bytes([b"__imp_".as_slice(), imp.name].concat());
                names.push(NamedSymbol { name, kind: Kind::Import(false) });
                if matches!(imp.ty, IMPORT_CODE | IMPORT_CONST) {
                    names.push(NamedSymbol {
                        name: imp.name,
                        kind: Kind::Import(imp.ty == IMPORT_CODE),
                    });
                }
            }
            FileKind::Bitcode(_) => {
                let (triple, module) = lto::parse_lazy(&self.input.to_string(), self.input.data)?;
                self.kind = FileKind::Bitcode(triple);
                self.directives = module.directives;
                names = module.symbols;
            }
            FileKind::Resource | FileKind::ResourceObject(_) => (),
            FileKind::ImportTable(..) | FileKind::BfdImport(..) => unreachable!(),
        }

        // /wholearchive extracts ordinary objects even from a library
        // that also contains imports. A direct call may still resolve
        // locally, so defer imports until we know which ones we need.
        if self.is_import_member() && self.input.archive.is_some() {
            self.alive = false;
        }
        // A library may contain objects for other machines.
        if self.alive {
            self.check_machine::<E>()?;
        }
        let mut weak = Vec::new();
        if let Some(obj) = self.object() {
            // The globals are in raw symbol order. Skip local and
            // auxiliary records between consecutive global names.
            let mut ids = self.symbols.iter_mut();
            let mut next = 0;
            for (j, global) in self.globals.iter().enumerate() {
                let raw = global.raw;
                let slot = ids.nth((raw - next) as usize).unwrap();
                next = raw + 1;
                let name = obj.symbols.get(raw as usize).unwrap().name()?;
                bins.record(name, slot);
                if let Kind::Weak(_, search) = global.kind
                    && search != IMAGE_WEAK_EXTERN_SEARCH_ALIAS
                {
                    weak.push(Definition { file: id, index: j as u32 });
                }
            }
        } else {
            // Imports and bitcode have consecutive indices.
            self.symbols.resize(names.len(), SymbolId::AUX);
            self.globals.reserve_exact(names.len());
            for (i, (sym, slot)) in names.into_iter().zip(&mut self.symbols).enumerate() {
                self.globals.push(Global { raw: i as u32, kind: sym.kind });
                bins.record(sym.name, slot);
            }
        }
        Ok(weak)
    }

    pub fn global_symbols(&self) -> impl Iterator<Item = (SymbolId, Kind)> + '_ {
        self.globals.iter().map(|g| (self.symbols[g.raw as usize], g.kind))
    }

    pub fn is_lto_input(&self) -> bool {
        matches!(self.kind, FileKind::Bitcode(_))
    }

    pub fn is_import_member(&self) -> bool {
        matches!(
            self.kind,
            FileKind::Import(_) | FileKind::ImportTable(..) | FileKind::BfdImport(..)
        )
    }

    fn import_table_symbol(
        obj: CoffObject<'static>,
        globals: &[Global],
    ) -> Option<(&'static [u8], ImportTableSymbol)> {
        // An import library has a descriptor and two terminators, each
        // defining a single external symbol in an .idata subsection.
        let mut defs = globals.iter().filter(|g| g.kind.is_definition());
        let g = defs.next()?;
        let Kind::Defined(index, 0) = g.kind else { return None };
        if defs.next().is_some() {
            return None;
        }
        let name = obj.symbols.get(g.raw as usize)?.name().ok()?;
        let symbol = match &obj.sections[index as usize].name {
            b".idata$2" if name.starts_with(b"__IMPORT_DESCRIPTOR_") => {
                let hdr = obj.sections.iter().find(|s| &s.name == b".idata$6")?;
                let (dll, _) = split_once(obj.section_data(hdr).ok()?, 0)?;
                ImportTableSymbol::Descriptor(dll)
            }
            b".idata$3" if name == b"__NULL_IMPORT_DESCRIPTOR" => ImportTableSymbol::NullDescriptor,
            b".idata$5" => {
                let stem = name.strip_prefix(b"\x7f")?.strip_suffix(b"_NULL_THUNK_DATA")?;
                ImportTableSymbol::NullThunk(stem)
            }
            _ => return None,
        };
        Some((name, symbol))
    }

    /// Recognize the three shapes GNU ld writes into a MinGW import
    /// library (see FileKind::BfdImport). The criteria are deliberately
    /// strict so that an ordinary object that merely has .idata
    /// sections is not misclassified.
    fn bfd_import_symbol(obj: CoffObject<'static>, globals: &[Global]) -> Option<BfdImport> {
        // (name, section index, value) for each definition, and the
        // names of undefined globals.
        let mut defs = Vec::new();
        let mut undefined = Vec::new();
        for g in globals {
            let name = obj.symbols.get(g.raw as usize)?.name().ok()?;
            match g.kind {
                Kind::Defined(sec, value) => defs.push((name, sec, value)),
                Kind::Undefined => undefined.push(name),
                _ => return None,
            }
        }
        let section = |name: &[u8; 8]| {
            obj.sections
                .iter()
                .find(|s| &s.name == name)
                .map(|hdr| (hdr, obj.section_data(hdr).unwrap_or(&[])))
        };
        let in_section = |def: &(&[u8], u32, u32), name: &[u8]| {
            def.2 == 0
                && obj.sections.get(def.1 as usize).is_some_and(|s| cstr_at(&s.name, 0) == name)
        };

        // One imported symbol: __imp_<sym> in .idata$5, the name in
        // .idata$6, and either a thunk named <sym> in .text (code), a
        // __nm_<sym> marker in .idata$6 (data), or nothing else (a
        // data import referenced only through __imp_<sym>).
        let imp = defs.iter().find(|(name, _, _)| name.starts_with(b"__imp_"));
        if let Some(imp) = imp
            && let Some(symbol) = imp.0.strip_prefix(b"__imp_").filter(|s| !s.is_empty())
            && in_section(imp, b".idata$5")
            && defs.len() <= 2
        {
            let (_, data6) = section(b".idata$6")?;
            let hint = u16::from_le_bytes(data6.get(..2)?.try_into().ok()?);
            let (named, _) = split_once(&data6[2..], 0)?;
            // The name looked up in the DLL can differ from the plain
            // symbol by an underscore (fileno is imported as _fileno;
            // __set_app_type as _set_app_type) or entirely (_setjmp
            // is imported as __intrinsic_setjmp). The other shape
            // checks identify the object, so accept any import name.
            if !named.is_empty()
                && let Some((_, data4)) = section(b".idata$4")
                && let Some((_, data5)) = section(b".idata$5")
                && data4.len() == 8
                && data5.len() == 8
                && section(b".idata$7").is_some_and(|(hdr, _)| hdr.size.get() == 4)
            {
                let code = if defs.iter().any(|d| d.0 == symbol && in_section(d, b".text")) {
                    true
                } else if defs.len() == 1
                    || defs.iter().any(|d| {
                        (d.0 == leak_bytes([b"__nm_".as_slice(), symbol].concat())
                            || d.0 == leak_bytes([b"__nm_".as_slice(), named].concat()))
                            && in_section(d, b".idata$6")
                    })
                {
                    false
                } else {
                    return None;
                };
                let head = *undefined.iter().find(|n| n.starts_with(b"_head_"))?;
                return Some(BfdImport::Symbol {
                    head,
                    name: symbol,
                    import_name: named,
                    hint,
                    code,
                });
            }
        }

        if defs.len() != 1 {
            return None;
        }
        let (name, _, _) = defs[0];
        // The descriptor object: _head_... in .idata$2.
        if name.starts_with(b"_head_") && in_section(&defs[0], b".idata$2") {
            let (hdr, _) = section(b".idata$2")?;
            if hdr.size.get() != 20 {
                return None;
            }
            let iname = undefined.iter().find(|n| n.ends_with(b"_iname"))?;
            return Some(BfdImport::Head { name, iname });
        }
        // The name object: the defined symbol is in .idata$7, whose
        // contents are the DLL name. Its .idata$4/.idata$5 sections
        // are the zero terminators of the lookup and address tables.
        if in_section(&defs[0], b".idata$7") {
            let (_, data) = section(b".idata$7")?;
            let (dll, _) = split_once(data, 0)?;
            let zero_slot = |n: &[u8; 8]| {
                section(n).is_none_or(|(_, d)| d.len() == 8 && d.iter().all(|&b| b == 0))
            };
            if dll.len() >= 5
                && dll.contains(&b'.')
                && !dll.contains(&b'/')
                && zero_slot(b".idata$4")
                && zero_slot(b".idata$5")
            {
                return Some(BfdImport::Name { name, dll });
            }
        }
        None
    }

    fn machine(&self) -> u16 {
        match self.kind {
            FileKind::Object(obj) | FileKind::ResourceObject(obj) => obj.machine,
            FileKind::Import(imp) => imp.machine,
            FileKind::ImportTable(machine, _) | FileKind::BfdImport(machine, _) => machine,
            FileKind::Resource | FileKind::Bitcode(_) => IMAGE_FILE_MACHINE_UNKNOWN,
        }
    }

    pub fn is_compatible<E: Target>(&self) -> bool {
        if let FileKind::Bitcode(triple) = self.kind {
            return lto::supports(triple);
        }
        // OLDNAMES.lib and the CRT contain machine-independent alias objects.
        let machine = self.machine();
        machine == E::MACHINE || machine == IMAGE_FILE_MACHINE_UNKNOWN
    }

    pub fn check_machine<E: Target>(&self) -> Result<(), String> {
        if let FileKind::Bitcode(triple) = self.kind {
            return lto::check_target(triple);
        }
        if self.is_compatible::<E>() {
            return Ok(());
        }
        Err(format!("incompatible machine type {:#x}, expected {:#x}", self.machine(), E::MACHINE))
    }

    fn read_symbols(&mut self, obj: CoffObject<'static>) -> Result<(), String> {
        self.symbols = vec![SymbolId::AUX; obj.symbols.len()];
        for (i, sym) in obj.symbols.iter() {
            sym.check_aux(i)?;
            let section = sym.section_number();
            if section > 0 && section as usize > obj.sections.len() {
                return Err(format!("invalid section number {section} for symbol {i}"));
            }
            self.symbols[i] = SymbolId::LOCAL;
            if section == IMAGE_SYM_ABSOLUTE {
                match sym.name()? {
                    b"@feat.00" => {
                        self.features = sym.value();
                        continue;
                    }
                    b"@comp.id" => continue,
                    _ => (),
                }
            }
            let kind = match sym.storage_class() {
                IMAGE_SYM_CLASS_EXTERNAL => match section {
                    IMAGE_SYM_UNDEFINED if sym.value() == 0 => Kind::Undefined,
                    IMAGE_SYM_UNDEFINED => {
                        self.num_common_symbols += 1;
                        Kind::Common(sym.value())
                    }
                    IMAGE_SYM_ABSOLUTE => Kind::Absolute(sym.value()),
                    n if n > 0 => Kind::Defined(n as u32 - 1, sym.value()),
                    _ => {
                        return Err(format!(
                            "invalid section number {section} for external symbol {i}"
                        ));
                    }
                },
                IMAGE_SYM_CLASS_WEAK_EXTERNAL => {
                    let aux = sym
                        .weak_external()
                        .ok_or_else(|| format!("missing weak external record for symbol {i}"))?;
                    if aux.tag_index as usize >= obj.symbols.len() {
                        return Err(format!("invalid weak external target for symbol {i}"));
                    }
                    Kind::Weak(aux.tag_index, aux.characteristics)
                }
                _ => continue,
            };
            self.globals.push(Global { raw: i as u32, kind });
        }
        Ok(())
    }

    pub fn object(&self) -> Option<CoffObject<'static>> {
        if let FileKind::Object(obj) = self.kind { Some(obj) } else { None }
    }

    pub fn is_delayed(&self, args: &Args) -> bool {
        let FileKind::Import(imp) = self.kind else { return false };
        args.delay_loads.iter().any(|name| imp.dll.eq_ignore_ascii_case(name.as_bytes()))
    }
}
