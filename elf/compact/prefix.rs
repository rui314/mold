//! Keep contributions that cannot be rewritten at the beginning of each
//! section. Ordinary relocation then gives them their final offsets.
use super::Sections;
use crate::arch::Target;
use crate::chunks::{self, ChunkId};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::{ObjectFile, display_file};
use mold_common::parallel::stable_partition;
use rayon::prelude::*;

// A partial link may have put several CUs in one input section. Check
// every unit against its own section boundary before moving any of them.
fn supported<E: Target>(file: &mut ObjectFile<E>) -> bool {
    let mut found = false;
    for &idx in &file.debug_info_sections {
        let i = idx as usize;
        let Some(sec) = file.section(i) else { continue };
        if !sec.is_alive() || sec.sh_size == 0 {
            continue;
        }
        let mut data = if sec.is_compressed() {
            let name = sec.name(file);
            let input = file.base.section_contents_from_shdr(file.shdr(i));
            let sec = file.sections.section_mut(i).unwrap();
            sec.uncompress(&display_file(&file.base.filename, file.archive_name), name, input);
            sec.contents()
        } else {
            sec.contents()
        };
        while !data.is_empty() {
            let Some((_, size)) = super::unit_header::<E>(data) else { return false };
            data = &data[size..];
            found = true;
        }
    }
    found
}

/// Groups the fixed inputs at the start of each debug section before
/// relocation. Records the first byte we may rewrite in each section.
/// The buffers stay empty until `output::load` fills them.
pub(crate) fn prepare<E: Target>(ctx: &mut Context<E>) -> Option<Box<Sections>> {
    if ctx.args.emit_relocs || ctx.gnu_debuglink.is_some() {
        return None;
    }
    let _t = ctx.timer("partition_debug_sections");
    let mut sections = Box::<Sections>::default();
    let mut entries = sections.entries();

    // Keep each object's debug sections together. We assume that the
    // fixed objects have no references into the sections we rewrite.
    let mut fixed = vec![false; ctx.objs.pool_len()];
    for &chunk in &ctx.chunks {
        let hdr = ctx.chunk_header(chunk);
        let name: &[u8] = hdr.name;
        if name == b".gdb_index" && chunk != ChunkId::GdbIndex {
            return None;
        }
        if !name.starts_with(b".debug_") {
            continue;
        }
        if let Some((_, sec)) = entries.iter_mut().find(|(n, _)| n.as_bytes() == name) {
            let id = chunk.as_output_section()?;
            if sec.id.replace(id).is_some()
                || hdr.is_alloc()
                || hdr.shdr.sh_type.get() != SHT_PROGBITS
            {
                return None;
            }
        } else if !matches!(
            name,
            b".debug_str"
                | b".debug_line_str"
                | b".debug_ranges"
                | b".debug_frame"
                | b".debug_gdb_scripts"
                | b".debug_macinfo"
        ) {
            // Unhandled indexes, macros and type units may refer to DIEs
            // or line tables in the same file without a relocation.
            let id = chunk.as_output_section()?;
            for m in &ctx.output_sections[id.index()].members {
                fixed[m.file().index()] = true;
            }
        }
    }

    let info = sections.info.id?;
    let unsupported: Vec<_> = ctx
        .objs
        .par_iter_mut()
        .filter_map(|file| {
            let i = file.id().index();
            (!fixed[i] && !supported(file)).then_some(i)
        })
        .collect();
    for i in unsupported {
        fixed[i] = true;
    }
    if ctx.output_sections[info.index()].members.iter().all(|m| fixed[m.file().index()]) {
        return None;
    }

    // Keep the DWARF32-first order from sort_debug_info_sections within
    // each half. We assume the fixed prefix leaves room for the remaining
    // DWARF32 contributions below 4 GiB.
    for (_, sec) in sections.entries() {
        let Some(id) = sec.id else { continue };
        let members = &mut ctx.output_sections[id.index()].members;
        let n = stable_partition(members, |m| fixed[m.file().index()]);
        if n != 0 && n < members.len() {
            chunks::compute_section_size(ctx, ChunkId::Output(id));
        }
        // Include any alignment padding before the first movable member.
        let out = &ctx.output_sections[id.index()];
        sec.prefix = match out.members.get(n) {
            Some(&m) => ctx.input_section(m).offset() as usize,
            None => out.hdr.shdr.sh_size.get() as usize,
        };
    }
    Some(sections)
}
