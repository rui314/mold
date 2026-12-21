//! Sections of live object files.

use std::sync::atomic::AtomicBool;

use mold_common::bytes::display;

use crate::arch::Address;
use crate::coff::*;
use crate::input_files::{FileId, InputFile};
use crate::symbol::{Origin, SymbolId};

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
    pub children: Vec<u32>,
    pub live: AtomicBool,
    pub replacement: Option<SectionId>,
    pub addr: Option<Address>,
}

impl InputSection {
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
/// Files with no duplicates don't need a translation table.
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
        winner: impl Fn(usize, SymbolId) -> bool,
    ) -> Result<(Self, usize), String> {
        // A child can precede its parent, and associations can be nested.
        // Follow each chain to a leader or a previously visited section,
        // then give the same answer to every child along the way.
        let mut keep = vec![None; groups.len()];
        let mut path = Vec::new();
        for i in 0..groups.len() {
            if keep[i].is_some() {
                continue;
            }
            let mut j = i;
            let selected = loop {
                if let Some(known) = keep[j] {
                    break known;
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
            keep[j] = Some(selected);
            for n in path.drain(..) {
                keep[n] = Some(selected);
            }
        }

        if !keep.contains(&Some(false)) {
            return Ok((Self::default(), groups.len()));
        }
        let mut count = 0;
        let indices = keep
            .into_iter()
            .map(|selected| {
                if selected == Some(true) {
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
        self.init_sections(&self.read_comdats()?, |_, _| true)
    }

    /// Expand only the sections selected for this link, in input order.
    pub fn init_sections(
        &mut self,
        groups: &[Comdat],
        winner: impl Fn(usize, SymbolId) -> bool,
    ) -> Result<(), String> {
        let Some(obj) = self.object() else { return Ok(()) };
        let (map, count) = SectionMap::select(groups, winner)?;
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
                children: vec![],
                live: AtomicBool::new(false),
                replacement: None,
                addr: None,
            });
        }

        // Create the edges only after all parents have been allocated.
        for (i, group) in groups.iter().enumerate() {
            if let Comdat::Associative(parent) = *group
                && let Some(child) = map.get(i as u32)
            {
                let parent = map.get(parent).unwrap();
                self.sections[parent as usize].children.push(child);
            }
        }
        self.section_map = map;
        Ok(())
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
        let (map, n) = SectionMap::select(&groups, |i, _| i == 5).unwrap();
        assert_eq!(n, 4);
        let indices: Vec<_> = (0..8).map(|i| map.get(i)).collect();
        assert_eq!(indices, [None, Some(0), Some(1), None, None, Some(2), None, Some(3)]);
    }

    #[test]
    fn cyclic_associations() {
        let groups = [Comdat::Associative(2), Comdat::Associative(0), Comdat::Associative(1)];
        assert!(SectionMap::select(&groups, |_, _| true).is_err());
    }
}
