//! Load relocated DWARF sections and install their replacements on success.

use rayon::prelude::*;

use super::Sections;
use crate::arch::Target;
use crate::chunks::compacted::CompactedSection;
use crate::chunks::{self, ChunkHeader, ChunkId};
use crate::context::Context;
use crate::elf::*;

/// Writes each selected output section into the `data` buffer of its
/// `compact::Section`, applying relocations as usual. For example,
/// `.debug_info` goes into `sections.info.data`.
/// Returns the combined size before compaction.
pub(super) fn load<E: Target>(ctx: &Context<E>, sections: &mut Sections) -> Option<usize> {
    ctx.shdr.as_ref()?;
    ctx.shstrtab.as_ref()?;
    // The string index needs the size of .debug_str to bound the
    // offsets it accepts. The strings themselves stay in place.
    let mut strings =
        ctx.chunks.iter().map(|&id| ctx.chunk_header(id)).filter(|hdr| hdr.name == b".debug_str");
    if let Some(hdr) = strings.next() {
        if strings.next().is_some() || !super::is_dwarf_section(hdr) {
            return None;
        }
        sections.string_size = usize::try_from(hdr.shdr.sh_size.get()).ok()?;
    }
    let before = sections
        .entries()
        .into_par_iter()
        .map(|(_, sec)| {
            let Some(id) = sec.id else { return 0 };
            let id = ChunkId::Output(id);
            let size = ctx.chunk_header(id).shdr.sh_size.get() as usize;
            sec.data = vec![0; size];
            chunks::write_to(ctx, id, &mut sec.data);
            size
        })
        .sum();
    (!sections.info.data.is_empty() && !sections.abbrev.data.is_empty()).then_some(before)
}

/// Replaces the original chunks with ones that own the rewritten buffers.
/// Until this point we can discard the buffers and emit the original sections.
pub(super) fn install<E: Target>(ctx: &mut Context<E>, sections: &mut Sections) {
    let ty = ctx.output_section(sections.info.id.unwrap()).hdr.shdr.sh_type.get();
    let mut added = false;
    for (name, sec) in sections.entries() {
        let id = ChunkId::Compacted(ctx.compacted_sections.len() as u32);
        let mut hdr = ChunkHeader::<E>::new(name, ty, 0);
        if let Some(old) = sec.id {
            let orig = &ctx.output_sections[old.index()].hdr;
            hdr.shdr = orig.shdr;
            hdr.shndx = orig.shndx;
            let i = ctx.chunks.iter().position(|&c| c == ChunkId::Output(old)).unwrap();
            ctx.chunks[i] = id;
        } else {
            if sec.data.is_empty() {
                continue;
            }
            // Converting direct string references can create the first
            // .debug_str_offsets in the link. Append its header so all
            // existing section indices stay valid.
            assert_eq!(name, ".debug_str_offsets");
            hdr.shdr.sh_addralign.set(4);
            let table = &mut ctx.shdr.as_mut().unwrap().shdr;
            let size = size_of::<ElfShdr<E>>() as u64;
            hdr.shndx = (table.sh_size.get() / size) as u32;
            table.sh_size.set(table.sh_size.get() + size);
            ctx.chunks.push(id);
            added = true;
        }
        hdr.shdr.sh_size.set(sec.size() as u64);
        ctx.compacted_sections.push(CompactedSection {
            hdr,
            contents: std::mem::take(&mut sec.data),
            ranges: std::mem::take(&mut sec.ranges),
        });
    }

    // .gdb_index is appended to the output file after the other chunks.
    if let Some(i) = ctx.chunks.iter().position(|&id| id == ChunkId::GdbIndex) {
        ctx.chunks.remove(i);
        ctx.chunks.push(ChunkId::GdbIndex);
    }
    // Account for the new section name and its section symbol.
    if added {
        chunks::shstrtab::update_shdr(ctx);
        if ctx.chunks.contains(&ChunkId::Symtab) {
            chunks::symtab::update_shdr(ctx);
        }
    }
}
