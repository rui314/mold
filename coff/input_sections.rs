//! Sections of live object files.

use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

use mold_common::bytes::display;
use mold_common::fatal;

use crate::arch::{Address, Target};
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::symbol::{Global, Kind, Origin, SymbolId};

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
    pub hdr: &'static SectionHeader,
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
    // Each live input section belongs to exactly one output member.
    // Members can therefore set their addresses independently, even
    // when they come from the same file.
    addr: OnceLock<Address>,
}

impl InputSection {
    pub fn addr(&self) -> Option<Address> {
        self.addr.get().copied()
    }

    pub fn set_addr(&self, addr: Address) {
        self.addr.set(addr).unwrap();
    }

    pub fn flags(&self) -> u32 {
        self.hdr.characteristics.get()
    }

    pub fn size(&self) -> u32 {
        self.hdr.size.get()
    }

    pub fn is_live(&self) -> bool {
        self.live.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn is_comdat(&self) -> bool {
        self.flags() & IMAGE_SCN_LNK_COMDAT != 0
    }

    pub fn global_leader(&self) -> Option<SymbolId> {
        self.leader.filter(|id| id.is_global())
    }

    pub fn is_metadata(&self) -> bool {
        // All .debug$ subsections belong to CodeView, including those
        // the PDB writer doesn't consume. For example, clang can supply
        // a .debug$H hash for every type in .debug$T. Copying the hashes
        // into the image can add megabytes to a single DLL.
        self.flags() & (IMAGE_SCN_LNK_REMOVE | IMAGE_SCN_LNK_INFO) != 0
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
        let rva = self.addr().map_or(0, |a| a.rva);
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
                // Segment zero denotes an address outside the linked image.
                None if self.name == b".debug$S" => Address::default(),
                None => fail("relocation to a discarded section"),
            };
            E::relocate(dest, ty, target, rva.wrapping_add(offset), ctx.image_base)
                .unwrap_or_else(|msg| fail(msg));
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
/// Files without discarded sections don't need a translation table.
#[derive(Default)]
pub struct SectionMap(Vec<u32>);

impl SectionMap {
    const DISCARDED: u32 = u32::MAX;

    #[inline]
    pub fn get(&self, index: u32) -> Option<u32> {
        if self.0.is_empty() {
            return Some(index);
        }
        let n = self.0[index as usize];
        (n != Self::DISCARDED).then_some(n)
    }

    fn select(
        groups: &[Comdat],
        globals: &[Global],
        winner: impl Fn(usize, SymbolId) -> bool,
        omit: impl Fn(usize) -> Result<bool, String>,
    ) -> Result<(Self, usize), String> {
        #[derive(Clone, Copy, PartialEq)]
        enum Choice {
            Unknown,
            Keep,
            Discard,
            Debug,
        }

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
            if selected && omit(i)? {
                choices[i] = Choice::Debug;
            }
        }

        // Even an unused debug section can define an external symbol.
        // Keep such definitions for duplicate symbol diagnostics.
        if choices.contains(&Choice::Debug) {
            for g in globals {
                if let Kind::Defined(i, _) = g.kind
                    && choices[i as usize] == Choice::Debug
                {
                    choices[i as usize] = Choice::Keep;
                }
            }
        }

        if choices.iter().all(|&c| c == Choice::Keep) {
            return Ok((Self::default(), groups.len()));
        }
        let mut count = 0;
        let indices = choices
            .into_iter()
            .map(|selected| {
                if selected == Choice::Keep {
                    let index = count;
                    count += 1;
                    index
                } else {
                    Self::DISCARDED
                }
            })
            .collect();
        Ok((Self(indices), count as usize))
    }
}

impl InputFile {
    pub fn read_comdats(&self) -> Result<Vec<Comdat>, String> {
        let Some(obj) = self.object() else { return Ok(Vec::new()) };
        let mut groups = vec![Comdat::None; obj.sections.len()];
        for (i, sym) in obj.symbols.iter() {
            if sym.section_number() <= 0 {
                continue;
            }
            let index = sym.section_number() as usize - 1;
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
        let omit = |i: usize| {
            let hdr = &obj.sections[i];
            if args.debug || !hdr.name.starts_with(b".debug$") {
                return Ok(false);
            }
            // Still validate the offsets in the section header.
            obj.section_data(hdr)?;
            obj.relocations(hdr)?;
            Ok(true)
        };
        let (map, count) = SectionMap::select(groups, &self.globals, winner, omit)?;
        self.sections.reserve_exact(count);
        for (i, hdr) in obj.sections.iter().enumerate() {
            if map.get(i as u32).is_none() {
                continue;
            }
            let name = obj.section_name(hdr)?;
            let relocs = obj.relocations(hdr)?;
            for r in relocs {
                let i = r.symbol.get() as usize;
                if r.ty.get() != 0 && self.symbols.get(i).is_none_or(|&s| s == SymbolId::AUX) {
                    return Err(format!("{}: invalid relocation symbol index {i}", display(name)));
                }
            }
            self.sections.push(InputSection {
                name,
                hdr,
                align: hdr.alignment(),
                data: obj.section_data(hdr)?,
                relocs,
                leader: match groups[i] {
                    Comdat::Leader(_, key) => Some(key),
                    _ => None,
                },
                associative: matches!(groups[i], Comdat::Associative(_)),
                first_child: NO_SECTION,
                next_sibling: NO_SECTION,
                live: AtomicBool::new(false),
                replacement: None,
                addr: OnceLock::new(),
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
    use crate::symbol::SymbolTable;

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
        let (map, n) = SectionMap::select(&groups, &[], |i, _| i == 5, |_| Ok(false)).unwrap();
        assert_eq!(n, 4);
        let indices: Vec<_> = (0..8).map(|i| map.get(i)).collect();
        assert_eq!(indices, [None, Some(0), Some(1), None, None, Some(2), None, Some(3)]);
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
        let globals = [Global::new(b"hashes", 0, Kind::Defined(5, 0))];
        let (map, n) = SectionMap::select(&groups, &globals, |_, _| true, |_| Ok(true)).unwrap();
        assert_eq!(n, 4);
        let indices: Vec<_> = (0..6).map(|i| map.get(i)).collect();
        assert_eq!(indices, [Some(0), Some(1), None, None, Some(2), Some(3)]);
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
            assert_eq!(file.section_map.get(1).is_some(), debug);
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
        assert!(SectionMap::select(&groups, &[], |_, _| true, |_| Ok(true)).is_err());
    }
}
