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
    pub selection: u8,
    pub parent: Option<u32>,
    pub children: Vec<u32>,
    /// Discarded by COMDAT selection, before section GC.
    pub discarded: bool,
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
        !self.discarded && !self.is_metadata() && self.is_live() && self.replacement.is_none()
    }
}

impl InputFile {
    /// Read section data only for members actually extracted. A large
    /// library can contain many megabytes of unreferenced relocations.
    pub fn parse_sections(&mut self) -> Result<(), String> {
        let Some(obj) = self.object() else { return Ok(()) };
        self.sections.reserve_exact(obj.sections.len());
        for hdr in obj.sections {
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
                leader: None,
                selection: 0,
                parent: None,
                children: vec![],
                discarded: false,
                live: AtomicBool::new(false),
                replacement: None,
                addr: None,
            });
        }

        for (i, sym) in obj.symbols.iter() {
            if sym.section_number() <= 0 {
                continue;
            }
            let index = sym.section_number() as usize - 1;
            let sec = &mut self.sections[index];
            if !sec.is_comdat() {
                continue;
            }
            if let Some(aux) = sym.section_def() {
                sec.selection = aux.selection;
                if aux.selection == IMAGE_COMDAT_SELECT_ASSOCIATIVE {
                    let Some(parent) = aux.number.checked_sub(1) else {
                        return Err("associative COMDAT has no parent".into());
                    };
                    if parent as usize >= obj.sections.len() || parent as usize == index {
                        return Err(format!("invalid COMDAT parent section {}", aux.number));
                    }
                    sec.parent = Some(parent);
                    self.sections[parent as usize].children.push(index as u32);
                }
            } else if sec.selection != 0 && sec.parent.is_none() && sec.leader.is_none() {
                // The first symbol in this section after its definition
                // is the key. A local key still occupies that slot. A
                // later external symbol is an ordinary definition.
                sec.leader = Some(self.symbols[i]);
            }
        }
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
            n if n > 0 => Origin::Section(SectionId::new(id, n as usize - 1), sym.value()),
            _ => Origin::Undefined,
        }
    }
}
