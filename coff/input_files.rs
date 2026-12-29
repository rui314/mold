//! Input files. Reading a symbol table and extracting a member are
//! distinct steps. We can read all the symbol tables in parallel, even
//! for a link in which very few archive members are ultimately used.

use std::borrow::Cow;
use std::fs::File;
use std::path::Path;
use std::{fmt, io};

use mold_common::archive_file;
use mold_common::bytes::{display, os_str, split_once};
use mold_common::fatal;
use mold_common::mapped_file::read_contents;
use mold_common::mem::{leak, leak_bytes};
use mold_common::plugin;
use mold_common::symbol_map::Bins;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::Args;
use crate::coff::*;
use crate::input_sections::{InputSection, SectionMap};
use crate::symbol::{Definition, Global, Kind, NamedSymbol, SymbolId};
use crate::{gcc_lto, llvm_lto, repro};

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
    pub archive: Option<&'static Input>,
    pub data: &'static [u8],
}

// Keep the original handles until the PDB writer has merged the types.
// Members of an archive share one mapping and one handle.
#[cfg(windows)]
type OpenFiles = std::collections::BTreeMap<usize, (usize, File)>;
#[cfg(windows)]
static OPEN_FILES: std::sync::RwLock<Option<OpenFiles>> = std::sync::RwLock::new(None);

pub const MIN_READ: usize = 256 * 1024;

#[cfg(windows)]
pub fn keep_files_open() {
    *OPEN_FILES.write().unwrap() = Some(OpenFiles::new());
}

#[cfg(windows)]
pub fn close_files() {
    let files = OPEN_FILES.write().unwrap().take().unwrap_or_default();
    files.into_par_iter().for_each(drop);
}

fn open_file(path: &Path) -> io::Result<(File, &'static [u8])> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    let data = read_contents(&file, &metadata, path);
    Ok((file, data))
}

pub fn keep_for_scan(file: File, data: &[u8]) {
    #[cfg(not(windows))]
    let _ = (file, data);
    #[cfg(windows)]
    if data.len() >= MIN_READ
        && let Some(files) = &mut *OPEN_FILES.write().unwrap()
    {
        files.insert(data.as_ptr().addr(), (data.len(), file));
    }
}

pub fn read(path: &Path) -> io::Result<&'static [u8]> {
    let (file, data) = open_file(path)?;
    keep_for_scan(file, data);
    Ok(data)
}

pub fn must_read(path: &Path) -> &'static [u8] {
    read(path).unwrap_or_else(|e| fatal!("cannot open {}: {e}", path.display()))
}

/// On Windows a bulk read can be much cheaper than faulting in every
/// page of a mapping and trimming it from the working set on exit.
/// Limit the temporary space per worker and fall back to the original
/// slice if we cannot read it all in one go.
pub fn read_for_scan(data: &[u8], min_size: usize) -> Cow<'_, [u8]> {
    if !(min_size..=8 * 1024 * 1024).contains(&data.len()) {
        return Cow::Borrowed(data);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;

        let addr = data.as_ptr().addr();
        if let Some(files) = &*OPEN_FILES.read().unwrap()
            && let Some((&start, (len, file))) = files.range(..=addr).next_back()
            && addr - start + data.len() <= *len
        {
            let mut buf = vec![0; data.len()];
            if file.seek_read(&mut buf, (addr - start) as u64).ok() == Some(buf.len()) {
                return Cow::Owned(buf);
            }
        }
    }
    Cow::Borrowed(data)
}

impl Input {
    pub fn open(path: &Path) -> io::Result<(Self, File)> {
        let (file, data) = open_file(path)?;
        repro::record(path, data);
        let name = leak_bytes(path.as_os_str().as_encoded_bytes().to_vec());
        Ok((Self { name, archive: None, data }, file))
    }

    pub fn path(&self) -> &'static Path {
        Path::new(os_str(self.name))
    }

    pub fn archive_name(&self) -> Option<&'static [u8]> {
        self.archive.map(|a| a.name)
    }

    /// The header of a thin archive member has the file name but not
    /// the contents. Open it in the worker that will parse the object.
    pub fn members(self) -> impl IndexedParallelIterator<Item = Self> {
        let thin = self.data.starts_with(b"!<thin>\n");
        let path = self.path();
        let members: Vec<_> = archive_file::members(path, self.data).collect();
        let archive = Some(leak(self));
        members.into_par_iter().map(move |m| {
            if thin {
                let name = Path::new(os_str(m.name));
                let path = if repro::is_replaying() {
                    repro::rooted(name).unwrap_or_else(|| {
                        mold_common::path::clean_path(&path.with_file_name(name))
                    })
                } else {
                    path.with_file_name(name)
                };
                let (input, file) = Self::open(&path)
                    .unwrap_or_else(|e| fatal!("cannot open {}: {e}", path.display()));
                keep_for_scan(file, input.data);
                Self { archive, ..input }
            } else {
                Self { name: m.name, archive, data: m.data }
            }
        })
    }
}

impl fmt::Display for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(archive) = self.archive {
            write!(f, "{archive}({})", display(self.name))
        } else {
            write!(f, "{}", display(self.name))
        }
    }
}

#[derive(Clone, Copy)]
pub enum FileKind {
    Object { obj: CoffObject<'static>, has_gcc_ir: bool },
    Import(ImportObject<'static>),
    ImportTable(u16, ImportTableSymbol),
    Bitcode(&'static [u8]),
    GccLto(u16, &'static plugin::Input),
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
    pub lto_output: bool,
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
        let mut file = Self::parse_headers(input, whole, false)?.expect("expected an object file");
        file.register_global_symbols::<E>(FileId(0), &mut Bins::new())?;
        Ok(file)
    }

    pub fn parse_headers(
        input: Input,
        whole_archive: bool,
        has_gcc_plugin: bool,
    ) -> Result<Option<Self>, String> {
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
                    // Look for GCC IR in parallel here. The .gnu.lto_ prefix
                    // alone is too long to fit in the section header.
                    let mut has_gcc_ir = false;
                    for hdr in obj.sections {
                        if &hdr.name == b".drectve" {
                            directives = obj.section_data(hdr)?;
                        } else if has_gcc_plugin && !has_gcc_ir && hdr.name[0] == b'/' {
                            has_gcc_ir =
                                obj.section_name(hdr).is_ok_and(|s| s.starts_with(b".gnu.lto_"));
                        }
                    }
                    FileKind::Object { obj, has_gcc_ir }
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

        let alive = input.archive.is_none() || whole_archive;
        Ok(Some(Self::new(input, kind, alive, directives)))
    }

    pub(crate) fn new(
        input: Input,
        kind: FileKind,
        alive: bool,
        directives: &'static [u8],
    ) -> Self {
        Self {
            input,
            kind,
            alive,
            replaced: false,
            lto_output: false,
            features: 0,
            num_common_symbols: 0,
            directives,
            globals: vec![],
            symbols: vec![],
            section_map: SectionMap::default(),
            sections: vec![],
        }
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
            FileKind::Object { obj, .. } => {
                // An import library contains ordinary COFF objects as well
                // as short imports. Identify them before registering any
                // names, since only the descriptor's definition survives.
                self.read_symbols(obj)?;
                if let Some((name, symbol)) = Self::import_table_symbol(obj, &self.globals) {
                    self.kind = FileKind::ImportTable(obj.machine, symbol);
                    self.globals.clear();
                    self.symbols.clear();
                    names.push(NamedSymbol { name, kind: Kind::Import(false) });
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
                let (triple, module) = llvm_lto::parse(&self.input.to_string(), self.input.data)?;
                self.kind = FileKind::Bitcode(triple);
                self.directives = module.directives;
                names = module.symbols;
            }
            FileKind::GccLto(_, input) => names = gcc_lto::symbols(input)?,
            FileKind::Resource | FileKind::ResourceObject(_) => (),
            FileKind::ImportTable(..) => unreachable!(),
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

    pub fn is_gcc_lto(&self) -> bool {
        matches!(self.kind, FileKind::GccLto(..))
    }

    pub fn is_lto_input(&self) -> bool {
        // Only LLVM bitcode can be recompiled for late references.
        matches!(self.kind, FileKind::Bitcode(_)) || !self.replaced && self.is_gcc_lto()
    }

    pub fn is_import_member(&self) -> bool {
        matches!(self.kind, FileKind::Import(_) | FileKind::ImportTable(..))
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

    pub fn machine(&self) -> u16 {
        match self.kind {
            FileKind::Object { obj, .. } | FileKind::ResourceObject(obj) => obj.machine,
            FileKind::Import(imp) => imp.machine,
            FileKind::ImportTable(machine, _) | FileKind::GccLto(machine, _) => machine,
            FileKind::Bitcode(_) => {
                llvm_lto::infer_machine(self.input.data).unwrap_or(IMAGE_FILE_MACHINE_UNKNOWN)
            }
            FileKind::Resource => IMAGE_FILE_MACHINE_UNKNOWN,
        }
    }

    pub fn is_compatible<E: Target>(&self) -> bool {
        if let FileKind::Bitcode(triple) = self.kind {
            return llvm_lto::machine(triple) == Some(E::MACHINE);
        }
        // OLDNAMES.lib and the CRT contain machine-independent alias objects.
        let machine = self.machine();
        machine == E::MACHINE || machine == IMAGE_FILE_MACHINE_UNKNOWN
    }

    pub fn check_machine<E: Target>(&self) -> Result<(), String> {
        if let FileKind::Bitcode(triple) = self.kind {
            return llvm_lto::check_target(triple, E::MACHINE);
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
                        if sym.name()? == b"__gnu_lto_slim" {
                            return Err(
                                "GCC LTO object requires a linker plugin. Link with gcc -flto"
                                    .into(),
                            );
                        }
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
        if let FileKind::Object { obj, .. } = self.kind { Some(obj) } else { None }
    }

    pub fn is_delayed(&self, args: &Args) -> bool {
        let FileKind::Import(imp) = self.kind else { return false };
        args.delay_loads.iter().any(|name| imp.dll.eq_ignore_ascii_case(name.as_bytes()))
    }
}
