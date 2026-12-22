//! Input files. Reading a symbol table and extracting a member are
//! distinct steps. We can read all the symbol tables in parallel, even
//! for a link in which very few archive members are ultimately used.

use std::fs::File;
use std::path::Path;
use std::{fmt, io};

use mold_common::archive_file;
use mold_common::bytes::{display, os_str, split_once};
use mold_common::fatal;
use mold_common::mapped_file::read_contents;
use mold_common::mem::leak_bytes;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::{Args, repro};
use crate::coff::*;
use crate::input_sections::{InputSection, SectionMap};
use crate::lto;
use crate::symbol::{Global, Kind, ParsedSymbol, SymbolId};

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
    Bitcode(&'static [u8]),
    Resource,
    ResourceObject(CoffObject<'static>),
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
        let (file, _) = Self::parse_symbols::<E>(input, whole)?.expect("expected an object file");
        Ok(file)
    }

    pub fn parse_symbols<E: Target>(
        input: Input,
        whole_archive: bool,
    ) -> Result<Option<(Self, Vec<ParsedSymbol>)>, String> {
        let mut names = Vec::new();
        let mut file = Self {
            input,
            kind: FileKind::Resource,
            alive: input.archive.is_none(),
            replaced: false,
            features: 0,
            num_common_symbols: 0,
            directives: &[],
            globals: vec![],
            symbols: vec![],
            section_map: SectionMap::default(),
            sections: vec![],
        };

        match get_file_type(input.data) {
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
                    file.kind = FileKind::ResourceObject(obj);
                } else {
                    file.kind = FileKind::Object(obj);
                    for hdr in obj.sections {
                        if &hdr.name == b".drectve" {
                            file.directives = obj.section_data(hdr)?;
                        }
                    }
                    file.read_symbols(obj, &mut names)?;
                    if let Some((name, symbol)) = Self::import_table_symbol(obj, &names) {
                        // The descriptor's relocations refer to pieces of
                        // .idata that short imports don't actually contain.
                        // Resolve its name to our synthesized table instead.
                        file.kind = FileKind::ImportTable(obj.machine, symbol);
                        names.clear();
                        file.symbols.clear();
                        names.push(ParsedSymbol::new(name, 0, Kind::Import(false)));
                    }
                }
            }
            FileType::Import => {
                let imp = ImportObject::parse(input.data)?;
                file.kind = FileKind::Import(imp);
                let name = leak_bytes([b"__imp_".as_slice(), imp.name].concat());
                names.push(ParsedSymbol::new(name, 0, Kind::Import(false)));
                if matches!(imp.ty, IMPORT_CODE | IMPORT_CONST) {
                    names.push(ParsedSymbol::new(imp.name, 1, Kind::Import(imp.ty == IMPORT_CODE)));
                }
            }
            FileType::Bitcode => {
                let (triple, module) = lto::parse_lazy(&input.to_string(), input.data)?;
                file.kind = FileKind::Bitcode(triple);
                file.directives = module.directives;
                names = module.symbols;
            }
            FileType::Resource => (),
            // Members for other tools cannot satisfy references.
            // Diagnose them only for explicit inputs and /wholearchive.
            _ if input.archive.is_some() && !whole_archive => return Ok(None),
            _ => return Err("unknown file type (expected a COFF object or archive)".into()),
        }

        // /wholearchive extracts ordinary objects even from a library
        // that also contains imports. A direct call may still resolve
        // locally, so defer the imports and build the DLL's tables from
        // just the symbols we end up importing.
        if !file.alive && whole_archive && !file.is_import_member() {
            file.alive = true;
        }

        // Merely reading a member's symbol table doesn't put the member
        // in the link. A library may contain objects for other machines.
        if file.alive {
            file.check_machine::<E>()?;
        }
        Ok(Some((file, names)))
    }

    pub fn global_symbols(&self) -> impl Iterator<Item = (SymbolId, Kind)> + '_ {
        self.globals.iter().map(|g| (self.symbols[g.raw as usize], g.kind))
    }

    pub fn is_lto_input(&self) -> bool {
        matches!(self.kind, FileKind::Bitcode(_))
    }

    pub fn is_import_member(&self) -> bool {
        matches!(self.kind, FileKind::Import(_) | FileKind::ImportTable(..))
    }

    fn import_table_symbol(
        obj: CoffObject<'static>,
        names: &[ParsedSymbol],
    ) -> Option<(&'static [u8], ImportTableSymbol)> {
        // An import library has a descriptor and two terminators, each
        // defining a single external symbol in an .idata subsection.
        let mut defs = names.iter().filter(|g| g.kind.is_definition());
        let g = defs.next()?;
        let Kind::Defined(index, 0) = g.kind else { return None };
        let symbol = match &obj.sections[index as usize].name {
            b".idata$2" if g.name.starts_with(b"__IMPORT_DESCRIPTOR_") => {
                let hdr = obj.sections.iter().find(|s| &s.name == b".idata$6")?;
                let (dll, _) = split_once(obj.section_data(hdr).ok()?, 0)?;
                ImportTableSymbol::Descriptor(dll)
            }
            b".idata$3" if g.name == b"__NULL_IMPORT_DESCRIPTOR" => {
                ImportTableSymbol::NullDescriptor
            }
            b".idata$5" => {
                let stem = g.name.strip_prefix(b"\x7f")?.strip_suffix(b"_NULL_THUNK_DATA")?;
                ImportTableSymbol::NullThunk(stem)
            }
            _ => return None,
        };
        defs.next().is_none().then_some((g.name, symbol))
    }

    fn machine(&self) -> u16 {
        match self.kind {
            FileKind::Object(obj) | FileKind::ResourceObject(obj) => obj.machine,
            FileKind::Import(imp) => imp.machine,
            FileKind::ImportTable(machine, _) => machine,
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

    fn read_symbols(
        &mut self,
        obj: CoffObject<'static>,
        names: &mut Vec<ParsedSymbol>,
    ) -> Result<(), String> {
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
            names.push(ParsedSymbol::new(sym.name()?, i as u32, kind));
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
