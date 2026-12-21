//! Sections of live object files.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::Relaxed};

use mold_common::bytes::display;
use mold_common::fatal;

use crate::arch::{Address, Target};
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::symbol::{Definition, Global, Kind, Origin, SymbolId, SymbolTable};

/// Section indices in the linker start at zero. Only the COFF records
/// and the final PE section numbers start at one.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SectionId {
    pub file: FileId,
    pub index: u32,
}

impl SectionId {
    pub fn new(file: FileId, index: usize) -> Self {
        Self { file, index: index as u32 }
    }
}

// Even BigObj uses a 32-bit section count, so this can't be an index.
const NO_SECTION: u32 = u32::MAX;

pub struct InputSection {
    pub name: &'static [u8],
    // Uninitialized data has a size but no bytes in the object.
    pub size: u32,
    pub flags: u32,
    pub align: u32,
    pub data: &'static [u8],
    pub relocs: &'static [Reloc],
    /// The COMDAT leader, or SymbolId::LOCAL if the key is private to
    /// the object. Associated sections instead have a parent section.
    leader: Option<SymbolId>,
    pub associative: bool,
    // Each associative COMDAT has exactly one parent. Store its
    // sibling link here to avoid allocating a Vec for every function.
    first_child: u32,
    next_sibling: u32,
    pub live: AtomicBool,
    pub replacement: Option<SectionId>,
    // Layout gives each input exactly one writer. Readers run after the
    // parallel layout pass has joined, as for ELF InputSection::offset.
    // Output section numbers start at one, leaving zero for dead inputs.
    output_section: AtomicU16,
    offset: AtomicU32,
    rva: AtomicU32,
}

impl InputSection {
    fn new(name: &'static [u8], size: u32, align: u32, flags: u32) -> Self {
        Self {
            name,
            size,
            align,
            flags,
            data: &[],
            relocs: &[],
            leader: None,
            associative: false,
            first_child: NO_SECTION,
            next_sibling: NO_SECTION,
            live: AtomicBool::new(false),
            replacement: None,
            output_section: AtomicU16::new(0),
            offset: AtomicU32::new(0),
            rva: AtomicU32::new(0),
        }
    }

    pub fn addr(&self) -> Option<Address> {
        let section = self.output_section.load(Relaxed);
        (section != 0).then(|| Address {
            section,
            offset: self.offset.load(Relaxed),
            rva: self.rva.load(Relaxed),
        })
    }

    pub fn set_addr(&self, addr: Address) {
        debug_assert_ne!(addr.section, 0);
        debug_assert!(self.addr().is_none());
        self.offset.store(addr.offset, Relaxed);
        self.rva.store(addr.rva, Relaxed);
        self.output_section.store(addr.section, Relaxed);
    }

    pub fn is_live(&self) -> bool {
        self.live.load(Relaxed)
    }

    pub fn is_comdat(&self) -> bool {
        self.flags & IMAGE_SCN_LNK_COMDAT != 0
    }

    pub fn global_leader(&self) -> Option<SymbolId> {
        self.leader.filter(|id| id.is_global())
    }

    pub fn is_metadata(&self) -> bool {
        // All .debug$ subsections belong to CodeView, including those
        // the PDB writer doesn't consume. For example, clang can supply
        // a .debug$H hash for every type in .debug$T. Copying the hashes
        // into the image can add megabytes to a single DLL.
        //
        // We don't emit DWARF. Its relocations into the program must
        // not keep otherwise unreachable code alive.
        self.flags & (IMAGE_SCN_LNK_REMOVE | IMAGE_SCN_LNK_INFO) != 0
            || self.name == b".debug"
            || self.name.starts_with(b".debug$")
            || self.name.starts_with(b".debug_")
            || matches!(
                self.name,
                b".drectve"
                    | b".llvm_addrsig"
                    | b".llvm.call-graph-profile"
                    | b".chks64"
                    | b".gfids$y"
                    | b".giats$y"
                    | b".gljmp$y"
                    | b".gehcont$y"
                    | b".sxdata"
            )
    }

    pub fn is_output(&self) -> bool {
        !self.is_metadata() && self.is_live() && self.replacement.is_none()
    }

    // The PE writer owns a disjoint part of the output buffer for this
    // section. Apply relocations immediately after copying its contents.
    pub fn write_to<E: Target>(&self, ctx: &Context<E>, file: FileId, buf: &mut [u8]) {
        if !self.data.is_empty() {
            buf.copy_from_slice(self.data);
        }
        self.apply_relocations(ctx, file, buf);
    }

    pub fn apply_relocations<E: Target>(&self, ctx: &Context<E>, file: FileId, buf: &mut [u8]) {
        let base = self.addr().unwrap_or_default();
        for rel in self.relocs {
            let ty = rel.ty.get();
            if ty == 0 {
                continue;
            }
            let fail = |msg| -> ! { self.bad_relocation(&ctx.files[file.index()], rel, msg) };
            let offset = rel.offset.get();
            let Some(dest) = buf.get_mut(offset as usize..) else {
                fail("relocation offset out of bounds");
            };
            let target = match ctx.address(file, rel.symbol.get()) {
                Some(a) => a,
                // A shared CodeView record may refer to a discarded section.
                // Leave its segment zero so the PDB writer drops the record.
                None if self.name == b".debug$S" => continue,
                None => fail("relocation to a discarded section"),
            };
            E::relocate(ctx, dest, ty, target, base.plus(offset)).unwrap_or_else(|msg| fail(msg));
        }
    }

    #[cold]
    fn bad_relocation(&self, file: &InputFile, rel: &Reloc, msg: &str) -> ! {
        let sym = file.object().unwrap().symbols.get(rel.symbol.get() as usize).unwrap();
        let name = sym.name().unwrap_or(b"<unknown>");
        fatal!(
            "{}: ({}+{:#x}): {msg} against {} (type {:#x})",
            file.input,
            display(self.name),
            rel.offset.get(),
            display(name),
            rel.ty.get()
        );
    }
}

/// One entry per input section, just long enough to choose the prevailing
/// COMDATs. Clang can emit four sections for each inline function, including
/// its debug and unwind records. On a large C++ link most of them are copies
/// that we discard before reading any of their relocations.
#[derive(Clone, Copy)]
pub enum Comdat {
    None,
    Unkeyed(u8),
    Leader(u8, SymbolId),
    Associative(u32),
}

/// The section numbers in the object never change. Once COMDATs have been
/// selected, SectionId instead indexes the dense array of retained sections.
/// As in ELF's SectionList, zero means discarded and the other entries
/// are dense indices plus one. Keep the table empty for an identity map.
#[derive(Default)]
pub struct SectionMap(Vec<u32>);

impl SectionMap {
    fn new(total: usize, retained: usize) -> Self {
        if total == retained { Self::default() } else { Self(vec![0; total]) }
    }

    fn insert(&mut self, index: usize, dense: u32) {
        if !self.0.is_empty() {
            self.0[index] = dense + 1;
        }
    }

    #[inline]
    pub fn get(&self, index: u32) -> Option<u32> {
        if self.0.is_empty() {
            return Some(index);
        }
        self.0[index as usize].checked_sub(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    Unknown,
    Keep,
    Discard,
    DebugLeaf,
}

fn select_sections(
    groups: &[Comdat],
    globals: &[Global],
    winner: impl Fn(usize, SymbolId) -> bool,
    omit: impl Fn(usize) -> bool,
) -> Result<Vec<Choice>, String> {
    // A child can precede its parent, and associations can be nested.
    // Follow each chain to a leader or a previously visited section,
    // then give the same answer to every child along the way.
    let mut choices = vec![Choice::Unknown; groups.len()];
    let mut path = Vec::new();
    for i in 0..groups.len() {
        if choices[i] != Choice::Unknown {
            continue;
        }
        let mut j = i;
        let selected = loop {
            if choices[j] != Choice::Unknown {
                break choices[j] != Choice::Discard;
            }
            match groups[j] {
                Comdat::Associative(parent) => {
                    if path.len() == groups.len() {
                        return Err("cyclic associative COMDAT".into());
                    }
                    path.push(j);
                    j = parent as usize;
                }
                Comdat::Leader(selection, key)
                    if key.is_global() && selection != IMAGE_COMDAT_SELECT_NODUPLICATES =>
                {
                    break winner(j, key);
                }
                _ => break true,
            }
        };
        let choice = if selected { Choice::Keep } else { Choice::Discard };
        choices[j] = choice;
        for n in path.drain(..) {
            choices[n] = choice;
        }

        // A debug record is usually a leaf. If another section
        // turns out to depend on it, the walk above promotes it
        // to Keep so that GC can follow the association.
        if selected && omit(i) {
            choices[i] = Choice::DebugLeaf;
        }
    }

    // Even an unused debug section can define an external symbol.
    // Keep such definitions for duplicate symbol diagnostics.
    if choices.contains(&Choice::DebugLeaf) {
        for g in globals {
            if let Kind::Defined(i, _) = g.kind
                && choices[i as usize] == Choice::DebugLeaf
            {
                choices[i as usize] = Choice::Keep;
            }
        }
    }

    Ok(choices)
}

impl InputFile {
    pub fn read_comdats(&self) -> Result<Vec<Comdat>, String> {
        let Some(obj) = self.object() else { return Ok(Vec::new()) };
        let mut groups = vec![Comdat::None; obj.sections.len()];
        for (i, sym) in obj.symbols.iter() {
            let section = sym.section_number();
            if section <= 0 {
                continue;
            }
            let index = section as usize - 1;
            if obj.sections[index].characteristics.get() & IMAGE_SCN_LNK_COMDAT == 0 {
                continue;
            }
            if let Some(aux) = sym.section_def() {
                groups[index] = if aux.selection == IMAGE_COMDAT_SELECT_ASSOCIATIVE {
                    let Some(parent) = aux.number.checked_sub(1) else {
                        return Err("associative COMDAT has no parent".into());
                    };
                    if parent as usize >= obj.sections.len() || parent as usize == index {
                        return Err(format!("invalid COMDAT parent section {}", aux.number));
                    }
                    Comdat::Associative(parent)
                } else if aux.selection == 0 {
                    Comdat::None
                } else {
                    Comdat::Unkeyed(aux.selection)
                };
            } else if let Comdat::Unkeyed(selection) = groups[index] {
                // The first symbol after the section definition is the
                // key. A local key occupies this slot too, even when an
                // ordinary external definition follows it.
                groups[index] = Comdat::Leader(selection, self.symbols[i]);
            }
        }
        Ok(groups)
    }

    #[cfg(test)]
    pub fn parse_sections(&mut self) -> Result<(), String> {
        let args = Args { debug: true, gc: true, ..Default::default() };
        self.init_sections(&args, &self.read_comdats()?, |_, _| true)
    }

    /// Expand only the sections selected for this link, in input order.
    pub fn init_sections(
        &mut self,
        args: &Args,
        groups: &[Comdat],
        winner: impl Fn(usize, SymbolId) -> bool,
    ) -> Result<(), String> {
        let Some(obj) = self.object() else { return Ok(()) };
        // CodeView records aren't copied to the image. Clang can emit
        // one .debug$S per function, so avoid expanding them when the
        // user didn't ask for a PDB.
        let choices = select_sections(groups, &self.globals, winner, |i| {
            !args.debug && obj.sections[i].name.starts_with(b".debug$")
        })?;
        let count = choices.iter().filter(|&&c| c == Choice::Keep).count();
        let mut map = SectionMap::new(choices.len(), count);
        self.sections.reserve_exact(count + self.num_common_symbols as usize);
        for (i, choice) in choices.into_iter().enumerate() {
            if choice == Choice::Discard {
                continue;
            }
            // Validate the section's bounds even for debug sections that
            // don't need an InputSection or a scan of their relocations.
            let hdr = &obj.sections[i];
            let data = obj.section_data(hdr)?;
            let relocs = obj.relocations(hdr)?;
            if choice == Choice::DebugLeaf {
                continue;
            }

            map.insert(i, self.sections.len() as u32);
            let name = obj.section_name(hdr)?;
            for r in relocs {
                if r.ty.get() == 0 {
                    continue;
                }
                let i = r.symbol.get() as usize;
                if self.symbols.get(i).is_none_or(|&s| s == SymbolId::AUX) {
                    return Err(format!("{}: invalid relocation symbol index {i}", display(name)));
                }
                // Base relocations are collected before writing the
                // section. An empty section has no writer at all.
                let off = r.offset.get();
                if off >= hdr.size.get() {
                    return Err(format!(
                        "{}+{off:#x}: relocation offset out of bounds",
                        display(name)
                    ));
                }
            }
            self.sections.push(InputSection {
                data,
                relocs,
                leader: match groups[i] {
                    Comdat::Leader(_, key) => Some(key),
                    _ => None,
                },
                associative: matches!(groups[i], Comdat::Associative(_)),
                ..InputSection::new(
                    name,
                    hdr.size.get(),
                    hdr.alignment(),
                    hdr.characteristics.get(),
                )
            });
        }

        // Only GC and ICF need the parent-to-child edges after selection.
        if args.gc || args.icf {
            for (i, group) in groups.iter().enumerate().rev() {
                if let Comdat::Associative(parent) = *group
                    && let Some(child) = map.get(i as u32)
                {
                    self.add_child(map.get(parent).unwrap(), child);
                }
            }
        }
        self.section_map = map;
        Ok(())
    }

    /// Allocate each prevailing common symbol in the object that
    /// defines it. Like other .bss contributions these follow file and
    /// symbol table order, independent of symbol interning.
    pub fn convert_common_symbols(&mut self, id: FileId, symbols: &mut SymbolTable) {
        if self.num_common_symbols == 0 {
            return;
        }
        let flags = IMAGE_SCN_CNT_UNINITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE;
        for (i, g) in self.globals.iter().enumerate() {
            let Kind::Common(size) = g.kind else { continue };
            let sym = &mut symbols[self.symbols[g.raw as usize]];
            if sym.origin != Origin::Common
                || sym.owner() != Some(Definition { file: id, index: i as u32 })
            {
                continue;
            }
            // COFF supplies only a size. Use natural alignment up to 32 bytes.
            let align = size.min(32).next_power_of_two();
            sym.origin = Origin::Section(SectionId::new(id, self.sections.len()), 0);
            self.sections.push(InputSection::new(b".bss", size, align, flags));
        }
    }

    pub fn add_child(&mut self, parent: u32, child: u32) {
        self.sections[child as usize].next_sibling = self.sections[parent as usize].first_child;
        self.sections[parent as usize].first_child = child;
    }

    pub fn children(&self, section: &InputSection) -> impl Iterator<Item = u32> + '_ {
        let mut next = section.first_child;
        std::iter::from_fn(move || {
            if next == NO_SECTION {
                return None;
            }
            let child = next;
            next = self.sections[child as usize].next_sibling;
            Some(child)
        })
    }

    /// Resolve the symbol as a file-local definition, for static symbols
    /// and for weak external fallbacks pointing at a static symbol.
    #[inline]
    pub fn local_origin(&self, id: FileId, index: u32) -> Origin {
        let Some(sym) = self.object().and_then(|o| o.symbols.get(index as usize)) else {
            return Origin::Undefined;
        };
        match sym.section_number() {
            IMAGE_SYM_ABSOLUTE => Origin::Absolute(sym.value()),
            n if n > 0 => match self.section_map.get(n as u32 - 1) {
                Some(index) => Origin::Section(SectionId { file: id, index }, sym.value()),
                None => Origin::Undefined,
            },
            _ => Origin::Undefined,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn associative_sections_follow_their_leaders() {
        // Some children precede their parents. Others share an ancestor
        // whose disposition was already determined by a previous walk.
        let mut symbols = SymbolTable::new();
        let key = symbols.intern(b"f");
        let groups = [
            Comdat::Associative(3),
            Comdat::None,
            Comdat::Associative(5),
            Comdat::Associative(4),
            Comdat::Leader(IMAGE_COMDAT_SELECT_ANY, key),
            Comdat::Leader(IMAGE_COMDAT_SELECT_ANY, key),
            Comdat::Associative(3),
            Comdat::Associative(2),
        ];
        use Choice::*;
        let choices = select_sections(&groups, &[], |i, _| i == 5, |_| false).unwrap();
        assert_eq!(choices, [Discard, Keep, Keep, Discard, Discard, Keep, Discard, Keep]);
    }

    #[test]
    fn omit_only_debug_leaves() {
        let groups = [
            Comdat::None,
            Comdat::Associative(0),
            Comdat::Associative(0),
            Comdat::Associative(4),
            Comdat::Associative(1),
            Comdat::None,
        ];
        let globals = [Global { raw: 0, kind: Kind::Defined(5, 0) }];
        use Choice::*;
        let choices = select_sections(&groups, &globals, |_, _| true, |_| true).unwrap();
        assert_eq!(choices, [Keep, Keep, DebugLeaf, DebugLeaf, Keep, Keep]);
    }

    #[test]
    fn codeview_and_associations() {
        use crate::arch::X86_64;
        use crate::input_files::Input;
        use mold_common::mem::leak_bytes;

        let names = [*b".pdata\0\0", *b".debug$S", *b".text\0\0\0", *b".xdata\0\0"];
        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(names.len() as u16),
            ..Default::default()
        };
        let mut buf = header.as_bytes().to_vec();
        for name in names {
            let section = SectionHeader { name, ..Default::default() };
            buf.extend_from_slice(section.as_bytes());
        }
        let input = Input { name: b"debug.obj", archive: None, data: leak_bytes(buf) };
        let groups =
            [Comdat::Associative(2), Comdat::Associative(2), Comdat::None, Comdat::Associative(2)];
        for (debug, gc, icf) in
            [(false, false, false), (false, true, false), (false, false, true), (true, true, false)]
        {
            let args = Args { debug, gc, icf, ..Default::default() };
            let mut file = InputFile::parse::<X86_64>(input, false).unwrap();
            file.init_sections(&args, &groups, |_, _| true).unwrap();
            let indices: Vec<_> = (0..4).map(|i| file.section_map.get(i)).collect();
            if debug {
                assert_eq!(indices, [Some(0), Some(1), Some(2), Some(3)]);
            } else {
                assert_eq!(indices, [Some(0), None, Some(1), Some(2)]);
            }
            let parent = file.section_map.get(2).unwrap() as usize;
            let children: Vec<_> = file.children(&file.sections[parent]).collect();
            if !gc && !icf {
                assert!(children.is_empty());
            } else if debug {
                assert_eq!(children, [0, 1, 3]);
            } else {
                assert_eq!(children, [0, 2]);
            }
        }
    }

    #[test]
    fn relocation_bounds() {
        use crate::arch::X86_64;
        use crate::input_files::Input;
        use mold_common::mem::leak_bytes;

        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(1),
            num_symbols: U32::new(2),
            symbol_offset: U32::new(70),
            ..Default::default()
        };
        let symbol = Symbol16 {
            name: *b".bss\0\0\0\0",
            section_number: U16::new(1),
            storage_class: IMAGE_SYM_CLASS_STATIC,
            num_aux: 1,
            ..Default::default()
        };
        let parse = |size, offset, index, ty| {
            let section = SectionHeader {
                name: symbol.name,
                size: U32::new(size),
                num_relocs: U16::new(1),
                reloc_offset: U32::new(60),
                characteristics: U32::new(IMAGE_SCN_CNT_UNINITIALIZED_DATA),
                ..Default::default()
            };
            let rel = Reloc { offset: U32::new(offset), symbol: U32::new(index), ty: U16::new(ty) };
            let buf = [
                header.as_bytes(),
                section.as_bytes(),
                rel.as_bytes(),
                symbol.as_bytes(),
                &[0; 18],
                &[0; 4],
            ]
            .concat();
            let input = Input { name: b"bounds.obj", archive: None, data: leak_bytes(buf) };
            InputFile::parse::<X86_64>(input, false)?.parse_sections()
        };
        let ty = IMAGE_REL_AMD64_ADDR64;
        assert!(parse(8, 0, 0, ty).is_ok());
        assert!(parse(0, 0, 0, ty).unwrap_err().contains("offset out of bounds"));
        assert!(parse(8, 8, 0, ty).unwrap_err().contains("offset out of bounds"));
        assert!(parse(8, 0, 1, ty).unwrap_err().contains("invalid relocation symbol"));
        assert!(parse(8, 0, 2, ty).unwrap_err().contains("invalid relocation symbol"));
        assert!(parse(0, u32::MAX, u32::MAX, IMAGE_REL_AMD64_ABSOLUTE).is_ok());
    }

    #[test]
    fn cyclic_associations() {
        let groups = [Comdat::Associative(2), Comdat::Associative(0), Comdat::Associative(1)];
        assert!(select_sections(&groups, &[], |_, _| true, |_| true).is_err());
    }
}
