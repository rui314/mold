//! Sections of live object files.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, Ordering::Relaxed};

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

    pub fn encode(self) -> u64 {
        (u64::from(self.file.0) << 32) | u64::from(self.index)
    }

    #[inline]
    pub fn get(self, files: &[InputFile]) -> &InputSection {
        &files[self.file.index()].sections[self.index as usize]
    }

    // Only follow an ICF replacement if this section has no address.
    #[inline]
    pub fn addr(self, files: &[InputFile]) -> Option<Address> {
        let sec = self.get(files);
        sec.assigned_addr().or_else(|| sec.replacement()?.get(files).assigned_addr())
    }

    #[inline]
    pub fn output_section(self, files: &[InputFile]) -> Option<u16> {
        let sec = self.get(files);
        sec.output_section().or_else(|| sec.replacement()?.get(files).output_section())
    }
}

// Even BigObj uses a 32-bit section count, so this can't be an index.
const NO_SECTION: u32 = u32::MAX;

pub struct InputSection {
    pub name: &'static [u8],
    pub size: u32,
    pub flags: u32,
    p2align: AtomicU8,
    // Keep the file offsets of the ranges checked by init_sections.
    // BSS has a size but no data in the object.
    data_offset: u32,
    reloc_offset: u32,
    num_relocs: u32,
    extended_reloc_count: bool,
    /// The COMDAT key, or SymbolId::LOCAL if there is no global key.
    leader: SymbolId,
    pub associative: bool,
    // Each associative COMDAT has exactly one parent. Store its
    // sibling link here to avoid allocating a Vec for every function.
    first_child: u32,
    next_sibling: u32,
    pub live: AtomicBool,
    pub address_taken: AtomicBool,
    icf_removed: AtomicBool,
    // Layout gives each input exactly one writer. Readers run after the
    // parallel layout pass has joined, as for ELF InputSection::offset.
    // Output section numbers start at one. Zero means no output address.
    output_section: AtomicU16,
    // During ICF, offset holds the dense vertex index. A folded
    // section stays live for CodeView but never gets an output
    // address. Keep its leader's ID here instead.
    offset: AtomicU32,
    rva: AtomicU32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<InputSection>() == 64);

impl InputSection {
    fn new(name: &'static [u8], size: u32, align: u32, flags: u32) -> Self {
        debug_assert!(align.is_power_of_two());
        Self {
            name,
            size,
            p2align: AtomicU8::new(align.trailing_zeros() as u8),
            flags,
            data_offset: 0,
            reloc_offset: 0,
            num_relocs: 0,
            extended_reloc_count: false,
            leader: SymbolId::LOCAL,
            associative: false,
            first_child: NO_SECTION,
            next_sibling: NO_SECTION,
            live: AtomicBool::new(false),
            address_taken: AtomicBool::new(false),
            icf_removed: AtomicBool::new(false),
            output_section: AtomicU16::new(0),
            offset: AtomicU32::new(NO_SECTION),
            rva: AtomicU32::new(0),
        }
    }

    pub fn alignment(&self) -> u32 {
        1 << self.p2align.load(Relaxed)
    }

    pub fn update_alignment(&self, align: u32) {
        debug_assert!(align.is_power_of_two());
        if align > self.alignment() {
            self.p2align.fetch_max(align.trailing_zeros() as u8, Relaxed);
        }
    }

    pub fn data(&self, file: &InputFile) -> &'static [u8] {
        if self.data_offset == 0 {
            return &[];
        }
        let start = self.data_offset as usize;
        &file.input.data[start..start + self.size as usize]
    }

    pub fn relocs(&self, file: &InputFile) -> &'static [Reloc] {
        if self.num_relocs == 0 {
            return &[];
        }
        // An extended count occupies the first record. Skip it here
        // since only the original file offset is guaranteed to fit in u32.
        let start =
            self.reloc_offset as usize + self.extended_reloc_count as usize * size_of::<Reloc>();
        let size = self.num_relocs as usize * size_of::<Reloc>();
        records_from_bytes(&file.input.data[start..start + size])
    }

    pub fn icf_index(&self) -> Option<u32> {
        let index = self.offset.load(Relaxed);
        (index != NO_SECTION).then_some(index)
    }

    pub fn set_icf_index(&self, index: u32) {
        self.offset.store(index, Relaxed);
    }

    pub fn replacement(&self) -> Option<SectionId> {
        self.icf_removed.load(Relaxed).then(|| SectionId {
            file: FileId(self.rva.load(Relaxed)),
            index: self.offset.load(Relaxed),
        })
    }

    pub fn set_replacement(&self, id: SectionId) {
        self.offset.store(id.index, Relaxed);
        self.rva.store(id.file.0, Relaxed);
        self.icf_removed.store(true, Relaxed);
    }

    fn output_section(&self) -> Option<u16> {
        let section = self.output_section.load(Relaxed);
        (section != 0).then_some(section)
    }

    /// Return the address assigned by layout. To follow references to
    /// functions folded by ICF, use SectionId::addr.
    pub fn assigned_addr(&self) -> Option<Address> {
        Some(Address {
            section: self.output_section()?,
            offset: self.offset.load(Relaxed),
            rva: self.rva.load(Relaxed),
        })
    }

    pub fn set_addr(&self, addr: Address) {
        debug_assert_ne!(addr.section, 0);
        debug_assert!(self.assigned_addr().is_none() && self.replacement().is_none());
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
        self.leader.is_global().then_some(self.leader)
    }

    fn is_dwarf(&self) -> bool {
        self.name.starts_with(b".debug_")
    }

    fn is_linker_only(&self) -> bool {
        // All .debug$ subsections belong to CodeView, including those
        // the PDB writer doesn't consume. For example, clang can supply
        // a .debug$H hash for every type in .debug$T. Copying the hashes
        // into the image can add megabytes to a single DLL.
        self.flags & (IMAGE_SCN_LNK_REMOVE | IMAGE_SCN_LNK_INFO) != 0
            || self.name == b".debug"
            || self.name.starts_with(b".debug$")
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

    // MinGW can copy DWARF to the image, but its relocations must
    // never keep code alive or cause imports.
    pub fn is_metadata(&self) -> bool {
        self.is_linker_only() || self.is_dwarf()
    }

    fn is_output_candidate(&self) -> bool {
        self.is_live() && !self.icf_removed.load(Relaxed) && !self.is_linker_only()
    }

    pub fn is_live_code_or_data(&self) -> bool {
        self.is_output_candidate() && !self.is_dwarf()
    }

    pub fn is_output(&self, args: &Args) -> bool {
        self.is_output_candidate() && (!self.is_dwarf() || (args.dwarf && self.size != 0))
    }

    // The PE writer owns a disjoint part of the output buffer for this
    // section. Apply relocations immediately after copying its contents.
    pub fn write_to<E: Target>(&self, ctx: &Context<E>, file: FileId, buf: &mut [u8]) {
        let data = self.data(&ctx.files[file.index()]);
        if !data.is_empty() {
            buf.copy_from_slice(data);
        }
        self.apply_relocations(ctx, file, buf);
    }

    fn apply_relocations<E: Target>(&self, ctx: &Context<E>, file: FileId, buf: &mut [u8]) {
        let base = self.assigned_addr().unwrap_or_default();
        for rel in self.relocs(&ctx.files[file.index()]) {
            if rel.ty.get() == 0 {
                continue;
            }
            let Some(dest) = buf.get_mut(rel.offset.get() as usize..) else {
                self.bad_relocation(
                    &ctx.files[file.index()],
                    rel,
                    "relocation offset out of bounds",
                );
            };
            self.apply_relocation(ctx, file, base, rel, dest);
        }
    }

    pub fn apply_relocation<E: Target>(
        &self,
        ctx: &Context<E>,
        file: FileId,
        base: Address,
        rel: &Reloc,
        dest: &mut [u8],
    ) {
        let fail = |msg| -> ! { self.bad_relocation(&ctx.files[file.index()], rel, msg) };
        let sym = rel.symbol.get();
        let target = if rel.ty.get() == E::SECTION_RELOCATION {
            ctx.symbol_section(file, sym).map(|section| Address { section, ..Address::default() })
        } else {
            ctx.address(file, sym)
        };
        let target = match target {
            Some(a) => a,
            // A shared CodeView record may refer to a discarded section.
            // Leave its segment unchanged so the PDB writer can drop it.
            None if self.name == b".debug$S" => return,
            // GCC leaves jump tables in .rdata with local references
            // into discarded COMDAT functions. GNU ld clears the fields,
            // including the addends, which are specific to the lost copy.
            // DWARF may also describe functions removed by GC.
            None if self.is_dwarf()
                || ctx.args.mingw && ctx.files[file.index()].is_discarded_local(sym) =>
            {
                E::relocation_field(dest, rel.ty.get()).unwrap_or_else(|msg| fail(msg)).fill(0);
                return;
            }
            None => fail("relocation to a discarded section"),
        };
        E::relocate(ctx, dest, rel.ty.get(), target, base.plus(rel.offset.get()))
            .unwrap_or_else(|msg| fail(msg));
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
            // Check the section and relocation table bounds even for
            // unused CodeView records. GC checks individual relocations
            // on first use, so later passes must only read live ones.
            let hdr = &obj.sections[i];
            let data = obj.section_data(hdr)?;
            let relocs = obj.relocations(hdr)?;
            if choice == Choice::DebugLeaf {
                continue;
            }

            map.insert(i, self.sections.len() as u32);
            let name = obj.section_name(hdr)?;
            self.sections.push(InputSection {
                data_offset: if data.is_empty() { 0 } else { hdr.data_offset.get() },
                reloc_offset: hdr.reloc_offset.get(),
                num_relocs: relocs.len() as u32,
                extended_reloc_count: hdr.has_extended_reloc_count(),
                leader: match groups[i] {
                    Comdat::Leader(_, key) => key,
                    _ => SymbolId::LOCAL,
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

    fn is_discarded_local(&self, raw: u32) -> bool {
        if self.symbols[raw as usize] != SymbolId::LOCAL {
            return false;
        }
        let sym = self.object().unwrap().symbols.get(raw as usize).unwrap();
        let n = sym.section_number();
        n > 0 && self.section_map.get(n as u32 - 1).is_none()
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
    use mold_common::mem::leak_bytes;

    use super::*;
    use crate::arch::X86_64;
    use crate::input_files::Input;

    #[test]
    fn dwarf_output() {
        let args = Args { dwarf: true, ..Args::default() };
        let sec = InputSection::new(b".debug_info", 8, 1, 0);
        assert!(!sec.is_output(&args));

        sec.live.store(true, Relaxed);
        assert!(sec.is_metadata());
        assert!(!sec.is_live_code_or_data());
        assert!(sec.is_output(&args));
        assert!(!sec.is_output(&Args::default()));

        for (size, flags) in [(0, 0), (8, IMAGE_SCN_LNK_REMOVE), (8, IMAGE_SCN_LNK_INFO)] {
            let sec = InputSection::new(b".debug_info", size, 1, flags);
            sec.live.store(true, Relaxed);
            assert!(!sec.is_output(&args));
        }
    }

    #[test]
    fn section_ranges() {
        let hdr = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(2),
            ..Default::default()
        };
        let bss = SectionHeader {
            size: U32::new(32),
            characteristics: U32::new(IMAGE_SCN_CNT_UNINITIALIZED_DATA | IMAGE_SCN_ALIGN_8192BYTES),
            ..Default::default()
        };
        let text = SectionHeader {
            size: U32::new(4),
            data_offset: U32::new(100),
            reloc_offset: U32::new(104),
            num_relocs: U16::new(u16::MAX),
            characteristics: U32::new(IMAGE_SCN_LNK_NRELOC_OVFL),
            ..Default::default()
        };
        let count = Reloc { offset: U32::new(2), ..Default::default() };
        let rel = Reloc { symbol: U32::new(42), ..Default::default() };
        let buf = [
            hdr.as_bytes(),
            bss.as_bytes(),
            text.as_bytes(),
            b"abcd",
            count.as_bytes(),
            rel.as_bytes(),
        ]
        .concat();
        let input = Input { name: b"ranges.obj", archive: None, data: leak_bytes(buf) };
        let mut file = InputFile::parse::<X86_64>(input, false).unwrap();
        file.parse_sections().unwrap();
        let bss = &file.sections[0];
        assert_eq!(bss.size, 32);
        assert_eq!(bss.alignment(), 8192);
        assert!(bss.data(&file).is_empty());
        assert!(bss.relocs(&file).is_empty());
        let text = &file.sections[1];
        assert_eq!(text.data(&file), b"abcd");
        assert_eq!(text.relocs(&file).len(), 1);
        assert_eq!(text.relocs(&file)[0].symbol.get(), 42);
    }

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
    fn cyclic_associations() {
        let groups = [Comdat::Associative(2), Comdat::Associative(0), Comdat::Associative(1)];
        assert!(select_sections(&groups, &[], |_, _| true, |_| true).is_err());
    }
}
