//! BTF (BPF Type Format) merging for relocatable links.
//!
//! When linking multiple BPF object files with `-r`, their `.BTF` and
//! `.BTF.ext` sections must be merged into single valid sections rather
//! than concatenated. Concatenation produces an invalid BTF blob because
//! each input's type table and string table is self-contained, and
//! references are relative to that input's own tables.
//!
//! The merge (built on top of the `aya-obj` parser, which reads and writes
//! every BTF field in the object's own endianness):
//! 1. Parses each input `.BTF` into a typed [`aya_obj::btf::Btf`].
//! 2. Concatenates the type and string tables, remapping every type-ID and
//!    string reference into the combined namespace via
//!    [`BtfType::remap`].
//! 3. Drops each input's `DATASEC` and re-emits one consolidated `DATASEC`
//!    per merged output section (see `append_consolidated_datasecs`), then
//!    rebuilds the blob with [`aya_obj::btf::Btf::to_bytes`].
//!
//! For `.BTF.ext`, the merge concatenates the func_info, line_info and
//! core_relo subsections, remapping type IDs and string offsets. The
//! insn_off values are shifted by the offset of the referenced program
//! section in the merged output section, so the result is valid without
//! any `.rel.BTF.ext` relocations. This subsection is handled at the byte
//! level (not through `aya-obj`'s structured form), because the insn_off
//! shift needs the raw `sec_name_off` of each section record, which the
//! structured form resolves away.
//!
//! This module is BPF-specific: it is only compiled for the BPF targets
//! (behind the `btf` feature) and is only invoked from the `-r` path for
//! those targets.

use std::collections::HashMap;

use aya_obj::btf::{Btf, BtfType, DataSec, DataSecEntry};
use object::Endianness;

use crate::arch::{Family, Target};
use crate::chunks::ChunkId;
use crate::context::Context;
use crate::elf::{SHF_ALLOC, ElfWord, STT_OBJECT, SymbolRecord};
use crate::input_files::ObjectFile;
use crate::input_sections::InputSectionId;
use mold_common::bytes::cstr_at;
use mold_common::warn;

const BTF_MAGIC: u16 = 0xeb9f;

/// Read a u32 from `data` at `off` with the given endianness.
fn r32(data: &[u8], off: usize, le: bool) -> u32 {
    let b = &data[off..off + 4];
    if le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}

/// Write a u32 to `buf` at `off` with the given endianness.
fn w32(buf: &mut [u8], off: usize, v: u32, le: bool) {
    let b = if le { v.to_le_bytes() } else { v.to_be_bytes() };
    buf[off..off + 4].copy_from_slice(&b);
}

/// Merge multiple parsed `.BTF` sections into one.
///
/// Each input is a complete BTF blob. The merge concatenates the type
/// tables and string tables, remapping all type-ID and string-offset
/// references. No deduplication is performed; types that are identical
/// across inputs appear multiple times. This keeps the implementation
/// simple and the output size predictable (sum of input sizes minus
/// per-input headers).
///
/// `DATASEC` types are handled the way libbpf's own relocatable linker
/// (`linker.c` `finalize_btf`) handles them: every input `DATASEC` is
/// dropped from the merged type table, and one *consolidated* `DATASEC` is
/// emitted per merged output section, listing every variable that lands in
/// that section. Each varinfo carries the variable's final in-section
/// offset (the section's merged base offset plus the variable's offset
/// within its input section, taken from the input's ELF symtab) and its
/// size, and the `DATASEC` size is the merged output section's size.
///
/// `var_maps[i]` carries input `i`'s per-section layout: each allocated
/// section's base offset within its merged output section, and each
/// variable's in-section offset as recorded in the input's ELF `.symtab`.
/// `merged_sections` lists the merged output sections in order as
/// (name, size) pairs.
///
/// The merged blob is serialized in the endianness of the first input (all
/// inputs share it, since they are the same target).
fn merge_btf(
    inputs: &[&Btf],
    var_maps: &[&InputVarMaps],
    merged_sections: &[(String, u32)],
) -> Result<MergeResult, String> {
    if inputs.is_empty() {
        return Err("no BTF inputs".into());
    }
    if inputs.len() != var_maps.len() {
        return Err("BTF input count mismatch".into());
    }
    let endianness = inputs[0].endianness();

    // Each input's types, indexed by type ID. `types[i][id]` is input `i`'s
    // type `id`; index 0 is the ID-0 `Unknown` placeholder.
    let types: Vec<Vec<&BtfType>> = inputs.iter().map(|b| b.types().collect()).collect();

    // String table bases: the byte offset of each input's string table in the
    // merged (concatenated) string table.
    let mut str_bases = Vec::with_capacity(inputs.len());
    let mut new_str_len = 0usize;
    for b in inputs {
        str_bases.push(new_str_len as u32);
        new_str_len += b.strings().len();
    }

    // Pass 1: for each input, compute an explicit type-ID map.
    //
    // The merged type table drops every input `DATASEC` (which is re-emitted
    // later as one consolidated `DATASEC` per output section, matching libbpf
    // `finalize_btf`). Dropping records shifts the merged IDs of every later
    // record in that input, so a single per-input base offset is no longer
    // correct. Instead, walk each input's type table once and record, for
    // every input type ID, its merged 1-based ID (0 for the `DATASECs` that
    // are dropped). The map is complete before pass 2 runs, so forward
    // references between types in the same input resolve correctly.
    let mut type_maps: Vec<Vec<u32>> = Vec::with_capacity(inputs.len());
    let mut next_merged_id = 1u32;
    for ts in &types {
        let mut map = vec![0u32; ts.len()];
        for id in 1..ts.len() {
            if matches!(ts[id], BtfType::DataSec(_)) {
                // Dropped; re-emitted as a consolidated DATASEC below.
                map[id] = 0;
            } else {
                map[id] = next_merged_id;
                next_merged_id += 1;
            }
        }
        type_maps.push(map);
    }

    // Build the merged string table (concatenation of the input tables).
    let mut strtab = Vec::with_capacity(new_str_len);
    for b in inputs {
        strtab.extend_from_slice(b.strings());
    }

    // Build the merged BTF, serializing in the inputs' endianness.
    let mut merged = Btf::new_with_endianness(endianness);

    // Pass 2: build the merged type table, copying every non-DATASEC type in
    // input order and remapping its type-ID references through the explicit
    // map and its string offsets through the per-input str base.
    for (i, ts) in types.iter().enumerate() {
        let s_base = str_bases[i];
        let map = &type_maps[i];
        for id in 1..ts.len() {
            if map[id] == 0 {
                // This type is a DATASEC: skip it entirely.
                continue;
            }
            let remapped = ts[id].remap(
                &|tid| {
                    // Remap a type ID through the explicit per-input map.
                    // Type IDs are 1-based; 0 means "no type".
                    if tid == 0 { 0 } else { map.get(tid as usize).copied().unwrap_or(0) }
                },
                &|off| {
                    // Remap a string offset: add this input's str base.
                    // Offset 0 is valid (empty string) and must stay 0.
                    if off == 0 { 0 } else { s_base + off }
                },
            );
            merged.add_type(remapped);
        }
    }

    // Append one consolidated DATASEC per merged output section. The input
    // DATASECs were dropped in pass 2; this re-emits them in the form libbpf
    // produces, with each variable's final in-section offset
    // (`sec_offsets[sec] + var_offsets[(sec, var)]`) baked in and the
    // section size set to the merged output section's size. The kernel
    // requires varinfos sorted by offset within a DATASEC (see
    // `btf_datasec_check_meta`). `merged_sections` is in output-section
    // order. A section gets a DATASEC iff some input carried a DATASEC for
    // it (libbpf's `has_btf` gate, set regardless of variable count); a
    // size-0 section is the one exception and is skipped, because the kernel
    // rejects a size-0 DATASEC (see `append_consolidated_datasecs`).
    append_consolidated_datasecs(
        &mut merged,
        inputs,
        &types,
        &type_maps,
        var_maps,
        merged_sections,
        &mut strtab,
    );

    // Finalize the string table (consolidated DATASECs may have appended
    // section names). `add_type` has already accumulated `type_len` and
    // `str_off` in the header; `set_strings` sets `str_len`.
    let str_len = strtab.len();
    merged.set_strings(strtab);

    // Per-input metadata for remapping .BTF.ext references. Each input's
    // explicit type map is carried here; `remap_ty` uses it to translate
    // func_info / core_relo type IDs into the merged ID space.
    let metas: Vec<InputMeta> = type_maps
        .iter()
        .zip(str_bases.iter())
        .map(|(tm, sb)| InputMeta {
            type_map: Some(tm.clone()),
            str_base: *sb,
        })
        .collect();

    Ok(MergeResult {
        data: merged.to_bytes(),
        metas,
        type_count: (merged.types().count() - 1) as u32,
        str_len,
    })
}

/// Per-input metadata for remapping references.
#[derive(Debug, Clone)]
pub struct InputMeta {
    /// Explicit type ID map: `type_map[i]` is the merged (1-based) type ID
    /// for this input's type ID `i`, or 0 if that type was a DATASEC (which
    /// is dropped from the merged table and re-emitted as a consolidated
    /// DATASEC). Index 0 is unused. `None` for the single-input passthrough
    /// case, where type IDs are unchanged.
    pub type_map: Option<Vec<u32>>,
    /// Byte offset of this input's string table in the merged string table.
    pub str_base: u32,
}

/// Result of merging `.BTF` sections.
pub struct MergeResult {
    /// The merged `.BTF` section bytes.
    pub data: Vec<u8>,
    /// Per-input metadata for remapping `.BTF.ext` references.
    pub metas: Vec<InputMeta>,
    /// Total number of types in the merged table.
    pub type_count: u32,
    /// Length of the merged string table.
    pub str_len: usize,
}

/// Merge multiple `.BTF.ext` sections into one.
///
/// The `.BTF.ext` section contains three subsections: func_info,
/// line_info, and core_relo. Each subsection starts with a u32
/// record_size, followed by a sequence of `btf_ext_info_sec` records:
/// `{sec_name_off: u32, num_info: u32, data: [u8]}`.
///
/// The merge concatenates the records from all inputs for each
/// subsection, remapping type IDs and string offsets. The insn_off
/// values in func_info and core_relo records are shifted by the
/// offset of the referenced program section in the merged output
/// section, so that the merged `.BTF.ext` is valid without any
/// `.rel.BTF.ext` relocations.
///
/// `section_shift` is called with the input index and the sec_name_off
/// from a section record, and returns the byte offset to add to every
/// insn_off in that record. It returns 0 if the section is not found.
pub fn merge_btf_ext(
    inputs: &[&[u8]],
    metas: &[InputMeta],
    le: bool,
    section_shift: &dyn Fn(usize, u32) -> u32,
) -> Result<Vec<u8>, String> {
    if inputs.is_empty() {
        return Err("no BTF.ext inputs".into());
    }
    if inputs.len() != metas.len() {
        return Err("BTF.ext input count mismatch".into());
    }

    // Parse each input's header to get the three subsection spans.
    struct Span {
        off: usize,
        len: usize,
    }
    let mut spans: Vec<[Span; 3]> = Vec::with_capacity(inputs.len());
    for data in inputs {
        if data.len() < 32 {
            return Err("BTF.ext section too small".into());
        }
        let magic = if le {
            u16::from_le_bytes([data[0], data[1]])
        } else {
            u16::from_be_bytes([data[0], data[1]])
        };
        if magic != BTF_MAGIC {
            return Err(format!("invalid BTF.ext magic 0x{magic:04x}"));
        }
        let hdr_len = r32(data, 4, le) as usize;
        let fi_off = r32(data, 8, le) as usize;
        let fi_len = r32(data, 12, le) as usize;
        let li_off = r32(data, 16, le) as usize;
        let li_len = r32(data, 20, le) as usize;
        let cr_off = r32(data, 24, le) as usize;
        let cr_len = r32(data, 28, le) as usize;
        spans.push([
            Span { off: hdr_len + fi_off, len: fi_len },
            Span { off: hdr_len + li_off, len: li_len },
            Span { off: hdr_len + cr_off, len: cr_len },
        ]);
    }

    // Determine the record size for each subsection.
    let mut rec_sizes = [0u32; 3];
    for s in 0..3 {
        for (i, data) in inputs.iter().enumerate() {
            let sp = &spans[i][s];
            if sp.len > 0 {
                rec_sizes[s] = r32(data, sp.off, le);
                break;
            }
        }
    }

    // Merge each subsection.
    let mut merged_subs: Vec<Vec<u8>> = Vec::with_capacity(3);

    for s in 0..3 {
        let mut sub: Vec<u8> = Vec::new();
        let rec_size = rec_sizes[s];
        if rec_size > 0 {
            sub.resize(4, 0);
            w32(&mut sub, 0, rec_size, le);
        }
        for (i, data) in inputs.iter().enumerate() {
            let sp = &spans[i][s];
            if sp.len == 0 || rec_size == 0 {
                continue;
            }
            let meta = &metas[i];
            let mut pos = sp.off + 4; // skip record_size
            let end = sp.off + sp.len;
            while pos + 8 <= end {
                let sec_name_off = r32(data, pos, le);
                let num_info = r32(data, pos + 4, le);
                let total = 8 + (num_info as usize) * rec_size as usize;
                if pos + total > end {
                    return Err("BTF.ext record past subsection".into());
                }

                // Get the shift for this section record's insn_off values.
                let shift = section_shift(i, sec_name_off);

                // Write the section record header with remapped name_off.
                let new_name = if sec_name_off == 0 {
                    0
                } else {
                    meta.str_base + sec_name_off
                };
                let hdr_off = sub.len();
                sub.resize(hdr_off + 8, 0);
                w32(&mut sub, hdr_off, new_name, le);
                w32(&mut sub, hdr_off + 4, num_info, le);

                // Copy the records, remapping type IDs, string offsets,
                // and shifting insn_off.
                for k in 0..num_info {
                    let rec_in = pos + 8 + k as usize * rec_size as usize;
                    let rec_out = sub.len();
                    sub.resize(rec_out + rec_size as usize, 0);
                    let rec_slice = &mut sub[rec_out..rec_out + rec_size as usize];
                    rec_slice.copy_from_slice(&data[rec_in..rec_in + rec_size as usize]);

                    // Remap based on subsection type.
                    match s {
                        0 => {
                            // func_info: {insn_off: u32, type_id: u32}
                            if rec_size >= 8 {
                                let insn = r32(rec_slice, 0, le) as u64;
                                w32(rec_slice, 0, (insn + shift as u64) as u32, le);
                                let ty = r32(rec_slice, 4, le);
                                w32(rec_slice, 4, remap_ty(meta, ty), le);
                            }
                        }
                        1 => {
                            // line_info: {insn_off, file_name_off, line, col}
                            if rec_size >= 16 {
                                let insn = r32(rec_slice, 0, le) as u64;
                                w32(rec_slice, 0, (insn + shift as u64) as u32, le);
                                let fno = r32(rec_slice, 4, le);
                                w32(
                                    rec_slice,
                                    4,
                                    if fno == 0 { 0 } else { meta.str_base + fno },
                                    le,
                                );
                            }
                        }
                        _ => {
                            // core_relo: {insn_off, type_id, access_str_off, ...}
                            if rec_size >= 12 {
                                let insn = r32(rec_slice, 0, le) as u64;
                                w32(rec_slice, 0, (insn + shift as u64) as u32, le);
                                let ty = r32(rec_slice, 4, le);
                                w32(rec_slice, 4, remap_ty(meta, ty), le);
                                let aso = r32(rec_slice, 8, le);
                                if aso != 0 {
                                    w32(rec_slice, 8, meta.str_base + aso, le);
                                }
                            }
                        }
                    }
                }
                pos += total;
            }
        }
        merged_subs.push(sub);
    }

    // Build the merged header.
    // magic(2) ver(1) flags(1) hdr_len(4)
    // func_info_off(4) func_info_len(4)
    // line_info_off(4) line_info_len(4)
    // core_relo_off(4) core_relo_len(4)
    // Offsets are relative to the end of the 32-byte header.
    let hdr_len: u32 = 32;
    let mut out = vec![0u8; 32];
    let magic_bytes = if le {
        BTF_MAGIC.to_le_bytes()
    } else {
        BTF_MAGIC.to_be_bytes()
    };
    out[0..2].copy_from_slice(&magic_bytes);
    out[2] = 1; // version
    out[3] = 0; // flags
    w32(&mut out, 4, hdr_len, le);
    let mut off = 0u32;
    for (j, sb) in merged_subs.iter().enumerate() {
        w32(&mut out, 8 + j * 8, off, le);
        w32(&mut out, 8 + j * 8 + 4, sb.len() as u32, le);
        off += sb.len() as u32;
    }
    for sb in &merged_subs {
        out.extend_from_slice(sb);
    }

    Ok(out)
}

fn remap_ty(meta: &InputMeta, ty: u32) -> u32 {
    if ty == 0 {
        return 0;
    }
    if let Some(map) = &meta.type_map {
        // Explicit map: handles the non-contiguous case where DATASECs were
        // dropped (their entries are 0) and non-DATASEC types shift up by a
        // per-input amount.
        *map.get(ty as usize).unwrap_or(&0)
    } else {
        // Single-input passthrough: IDs are unchanged.
        ty
    }
}

/// Per-input layout information used to bake DATASEC varinfo offsets.
struct InputVarMaps {
    /// Allocated section name -> base offset of this input's contribution
    /// within its merged output section.
    sec_offsets: HashMap<String, u32>,
    /// (section name, variable name) -> the variable's in-section offset as
    /// recorded in this input's ELF `.symtab`. This is the authoritative
    /// in-section offset: for non-`SHF_GNU_RETAIN` sections clang emits a
    /// BTF varinfo offset of 0, so the BTF field cannot be used.
    var_offsets: HashMap<(String, String), u32>,
}

/// Build the per-input layout map for one `.BTF` member. `osec_id` is the
/// input's `.BTF` section.
fn build_input_var_map<E: Target>(file: &ObjectFile<E>) -> InputVarMaps {
    let mut sec_offsets = HashMap::new();
    let mut var_offsets = HashMap::new();

    // Map each allocated section name to its base offset within the merged
    // output section. This mirrors how the `.BTF.ext` insn_off shift is
    // computed (see `InputBtf.sec_offsets`): `InputSection::offset` is the
    // offset within the output section. Unlike the `.BTF.ext` map, this one
    // must NOT skip sections that carry a relocation table: a data section
    // with relocations (e.g. a global pointer, `R_BPF_64_ABS64`) still needs
    // its base offset baked into its DATASEC varinfos.
    for s in file.sections.inputs() {
        if s.is_alive() && s.is_alloc() {
            let name = s.name(file).to_string();
            sec_offsets.entry(name).or_insert(s.offset() as u32);
        }
    }

    // Record each variable's in-section offset (st_value) in its section.
    let strtab = file.base.symbol_strtab;
    for sym in file.base.elf_syms.iter() {
        if sym.st_type() != STT_OBJECT {
            continue;
        }
        let shndx = sym.st_shndx();
        if shndx == 0 || shndx as usize >= file.num_elf_sections {
            // Undefined, ABS, or COMMON: not a variable in an allocated
            // section.
            continue;
        }
        let shdr = &file.base.shdrs[shndx as usize];
        if shdr.sh_flags.get() & SHF_ALLOC as u64 == 0 {
            continue;
        }
        let sec_name =
            String::from_utf8_lossy(cstr_at(file.base.shstrtab, shdr.sh_name.get() as usize)).into_owned();
        let var_name =
            String::from_utf8_lossy(cstr_at(strtab, sym.st_name() as usize)).into_owned();
        var_offsets.insert((sec_name, var_name), sym.st_value() as u32);
    }

    InputVarMaps { sec_offsets, var_offsets }
}

/// Append consolidated DATASECs to the merged type table. The input DATASECs
/// were dropped when the type table was built (see `merge_btf`); this
/// re-emits them in the form libbpf's own relocatable linker (`linker.c`
/// `finalize_btf`) produces: one DATASEC per merged output section that
/// carried a DATASEC BTF type in some input (libbpf's `has_btf` gate, set
/// regardless of the variable count), sized to the merged section, and
/// listing every variable that lands in that section, with each varinfo
/// carrying the variable's final in-section offset (`sec_offsets[sec] +
/// var_offsets[(sec, var)]`) and its size (the input BTF varinfo size, same
/// source libbpf uses: `src_var->size`). A size-0 section is the one
/// exception and is skipped, because the kernel rejects a size-0 DATASEC.
///
/// The kernel (`btf_datasec_check_meta`) requires the varinfos to be sorted
/// by ascending, non-overlapping offset, each with a non-zero size and
/// offset less than the DATASEC size. Variables are therefore collected
/// across all inputs and sorted by final offset before being emitted.
fn append_consolidated_datasecs(
    merged: &mut Btf,
    inputs: &[&Btf],
    types: &[Vec<&BtfType>],
    type_maps: &[Vec<u32>],
    var_maps: &[&InputVarMaps],
    merged_sections: &[(String, u32)],
    strtab: &mut Vec<u8>,
) {
    for (sec_name, sec_size) in merged_sections {
        // Collect (final_offset, merged_var_type, size) for every variable
        // that lands in this output section, across all inputs.
        let mut vars: Vec<(u32, u32, u32)> = Vec::new();
        // libbpf's `has_btf`: this output section had a DATASEC BTF type in
        // at least one input. It is set regardless of the variable count,
        // because a section can carry a DATASEC yet have zero variables.
        let mut has_btf = false;
        for (i, b) in inputs.iter().enumerate() {
            let map = &var_maps[i];
            let type_map = &type_maps[i];
            // Skip inputs that do not contribute to this section.
            let Some(&sec_off) = map.sec_offsets.get(sec_name) else {
                continue;
            };
            let ts = &types[i];
            for id in 1..ts.len() {
                let BtfType::DataSec(d) = ts[id] else {
                    continue;
                };
                // Does this input DATASEC name the section we are
                // consolidating?
                let is_our_sec = b
                    .string_at(d.name_offset)
                    .ok()
                    .is_some_and(|n| n.as_ref() == sec_name.as_str());
                if is_our_sec {
                    has_btf = true;
                    for e in &d.entries {
                        // Remap the variable's type ID to the merged
                        // space. A 0 means the var's type was a DATASEC
                        // (impossible in practice) or the id is out of
                        // range; skip such entries.
                        let merged_type = type_map
                            .get(e.btf_type as usize)
                            .copied()
                            .unwrap_or(0);
                        if merged_type == 0 {
                            continue;
                        }
                        // The in-section offset comes from the input's
                        // ELF symtab (st_value), not the BTF varinfo
                        // field (clang emits 0 for non-GNU_RETAIN
                        // sections). The varinfo offset is only used as
                        // a fallback, matching the pre-consolidation
                        // behaviour.
                        let Some(var_name) = var_name(b, ts, e.btf_type) else {
                            continue;
                        };
                        let final_off = match map.var_offsets.get(&(sec_name.clone(), var_name)) {
                            Some(&off) => off.wrapping_add(sec_off),
                            None => e.offset.wrapping_add(sec_off),
                        };
                        vars.push((final_off, merged_type, e.size));
                    }
                }
            }
        }
        // Emit a DATASEC for every section that had a DATASEC BTF type in
        // some input (libbpf's `has_btf` gate, which is set regardless of the
        // variable count). A size-0 section is the one exception: the kernel
        // rejects a DATASEC with size 0 (`btf_datasec_check_meta`: `!t->size`),
        // so it is skipped even though libbpf would emit one for it.
        if !has_btf || *sec_size == 0 {
            continue;
        }
        // The kernel requires varinfos sorted by ascending offset.
        vars.sort_unstable_by_key(|v| v.0);
        // Add the section name to the merged string table if not already
        // present, and record its offset.
        let name_off = find_or_add_str(strtab, sec_name.as_bytes()) as u32;
        // Emit the DATASEC.
        let entries = vars
            .iter()
            .map(|(off, ty, sz)| DataSecEntry {
                btf_type: *ty,
                offset: *off,
                size: *sz,
            })
            .collect();
        merged.add_type(BtfType::DataSec(DataSec::new(name_off, entries, *sec_size)));
    }
}

/// Resolve the name of the variable referenced by a DATASEC varinfo entry,
/// using the input's own BTF. `var_type` is the *input-local* (1-based)
/// type ID: a record's type ID is its 1-based index in the type table.
fn var_name(b: &Btf, ts: &[&BtfType], var_type: u32) -> Option<String> {
    let ty = *ts.get(var_type as usize)?;
    let BtfType::Var(v) = ty else {
        return None;
    };
    Some(b.string_at(v.name_offset).ok()?.into_owned())
}

/// Find the byte offset of a NUL-terminated string in the (already merged)
/// string table, appending it if absent. Returns the offset of the string's
/// first byte. The table is always NUL-prefixed at offset 0, so offset 0 is
/// the empty string and never a real name.
fn find_or_add_str(strtab: &mut Vec<u8>, s: &[u8]) -> usize {
    // Fast path: linear scan for an existing occurrence. The string table is
    // small (a few KB at most), so a scan is fine and avoids a hash map.
    // A match is valid only if it is followed by a NUL (so ".data" does not
    // match inside ".data2").
    let mut i = 1usize; // skip offset 0 (empty string)
    while i < strtab.len() {
        if strtab[i..].starts_with(s) {
            let end = i + s.len();
            if end < strtab.len() && strtab[end] == 0 {
                return i;
            }
        }
        i += 1;
    }
    // Not found: append "<s>\0" and return the offset.
    let off = strtab.len();
    strtab.extend_from_slice(s);
    strtab.push(0);
    off
}

/// Per-input BTF state gathered for the `.BTF.ext` insn_off shift.
struct InputBtf {
    /// The parsed `.BTF`, used to resolve a record's `sec_name_off` through
    /// the input's own string table.
    btf: Btf,
    /// The allocated (program) sections this input contributes to the merged
    /// output, mapped from section name (as a C string) to the section's
    /// offset within its merged output section.
    sec_offsets: HashMap<String, u32>,
}

/// Merge the `.BTF` and `.BTF.ext` sections for a relocatable link.
///
/// When several BPF objects are combined with `-r`, each carries its own
/// self-contained `.BTF` (type table + string table) and `.BTF.ext`
/// (func_info / line_info / core_relo). Concatenating them, as a plain
/// section copy would, produces an invalid blob: the second input's header
/// is embedded inside the first's type table, and every type-ID and string
/// reference is still relative to its own input's tables.
///
/// This pass runs after `compute_section_sizes` (so every member has its
/// final offset) and before `create_reloc_sections`. It
///
/// 1. collects each `.BTF` member in output-section order, merges them, and
///    stores the result so the output-section writer emits the merged bytes
///    instead of the concatenated inputs;
/// 2. does the same for `.BTF.ext`, baking the per-input insn_off shift so
///    that no `.rel.BTF.ext` relocations are needed;
/// 3. consolidates the input DATASEC types into one per merged output
///    section, baking each variable's final offset and the section's merged
///    size (see `append_consolidated_datasecs`), so
///    that no `.rel.BTF` relocations are needed; and
/// 4. clears the `.BTF` and `.BTF.ext` input sections' relocation tables, so
///    the `.rel.BTF` and `.rel.BTF.ext` output sections are left empty and
///    dropped.
///
/// The insn_off shift for a section record is the offset of the program
/// section the record references within the merged output. The record's
/// `sec_name_off` indexes the *input's* `.BTF` string table, so it is
/// resolved to a program-section name there and matched against the input's
/// allocated sections. This mirrors the `.rel.BTF.ext` relocations that a
/// plain copy would otherwise need, and matches what libbpf's own
/// `btf_ext__reloc` bakes in.
///
/// The DATASEC varinfo offsets are baked the same way: libbpf's own linker
/// rewrites each varinfo offset to `dst_off + src_var->offset` at merge time
/// and drops `.rel.BTF`, and libbpf's loader ignores `.rel.BTF` entirely, so
/// the baked value is the one that survives.
///
/// A single-input `.BTF`/`.BTF.ext` is left untouched: concatenation of one
/// input is the identity, and its `.rel.BTF`/`.rel.BTF.ext` are left for the
/// normal path.
///
/// The `.BTF` and `.BTF.ext` member sets are handled independently. It is
/// legal for them to differ: an input may carry `.BTF` without `.BTF.ext`
/// (e.g. a data-only object, or a stripped object). Each `.BTF.ext` member
/// is matched to the `.BTF` member of the same input file, and the merge
/// rebases its references through that input's merge metadata even when it
/// is the only `.BTF.ext` member. A `.BTF.ext` whose input has no `.BTF`
/// cannot be rebased (its `sec_name_off` values index a string table that
/// does not exist), so in that case the `.BTF.ext` merge is skipped and the
/// sections are left for the normal path.
pub fn merge_btf_sections<E: Target>(ctx: &mut Context<E>) {
    if E::FAMILY != Family::Bpf {
        return;
    }
    let _t = ctx.timer("merge_btf_sections");
    let le = E::IS_LITTLE;
    let endianness = if le { Endianness::Little } else { Endianness::Big };

    // Gather the members of a section by name, in output-section order.
    fn collect_members<E: Target>(ctx: &Context<E>, name: &[u8]) -> Vec<InputSectionId> {
        let Some(osec_id) = ctx
            .chunks
            .iter()
            .find(|&&id| ctx.chunk_header(id).name == name)
            .map(|&id| {
                let ChunkId::Output(id) = id else {
                    panic!();
                };
                id
            })
        else {
            return Vec::new();
        };
        ctx.output_sections[osec_id.index()]
            .members
            .iter()
            .copied()
            .filter(|m| {
                let isec = ctx.input_section(*m);
                isec.is_alive() && !isec.is_compressed()
            })
            .collect()
    }

    let btf_members = collect_members(ctx, b".BTF");
    let btf_ext_members = collect_members(ctx, b".BTF.ext");

    if btf_members.len() <= 1 && btf_ext_members.len() <= 1 {
        return;
    }

    if btf_members.is_empty() {
        // Without any .BTF there is nothing to merge, and .BTF.ext records
        // cannot be rebased because their sec_name_off values index an
        // input's .BTF string table. Leave the sections for the normal
        // path.
        return;
    }

    // Parse each `.BTF` input and build its program-section map. A `.BTF`
    // that fails to parse is reported and the whole merge is skipped, so the
    // output is left for the normal (concatenated) path rather than emitting
    // a partially-merged blob.
    let mut inputs_btf: Vec<InputBtf> = Vec::with_capacity(btf_members.len());
    let mut parse_error: Option<String> = None;
    for m in &btf_members {
        let isec = ctx.input_section(*m);
        let file = &ctx.objs[isec.file.index()];
        let Ok(btf) = Btf::parse(isec.contents(), endianness) else {
            parse_error = Some(format!("{}: invalid .BTF section", file.base.filename));
            break;
        };
        let mut sec_offsets = HashMap::new();
        for s in file.sections.inputs() {
            if s.is_alive() && s.is_alloc() && s.relsec_idx().is_none() {
                let name = s.name(file).to_string();
                sec_offsets.insert(name, s.offset() as u32);
            }
        }
        inputs_btf.push(InputBtf { btf, sec_offsets });
    }

    if let Some(msg) = parse_error {
        warn!("skipping BTF merge: {msg}; the output .BTF will be invalid");
        return;
    }

    // Merge the `.BTF` type and string tables. When there is a single
    // member, concatenation is the identity, but we still need its merge
    // metadata (an identity mapping) to rebase a lone `.BTF.ext` member.
    let var_maps: Vec<InputVarMaps> = btf_members
        .iter()
        .map(|&m| {
            let isec = ctx.input_section(m);
            let file = &ctx.objs[isec.file.index()];
            build_input_var_map(file)
        })
        .collect();
    let var_maps_refs: Vec<&InputVarMaps> = var_maps.iter().collect();
    // Merged (output) section sizes, in output-section order, keyed by
    // section name. These are final by the time this pass runs, so a DATASEC
    // can be given its section's merged size. The kernel rejects a DATASEC
    // with size 0. A DATASEC names an allocatable section (SHF_ALLOC), which
    // includes NOBITS sections such as .bss, so filter on the alloc flag
    // rather than the section type. The order matters: the consolidated
    // DATASECs are emitted in this same order (matching libbpf, which walks
    // its `secs` array in order).
    let mut merged_sections: Vec<(String, u32)> = Vec::new();
    for osec in &ctx.output_sections {
        if osec.hdr.shdr.sh_flags.get() & SHF_ALLOC as u64 != 0 {
            let name = osec.hdr.name.to_string();
            merged_sections.push((name, osec.hdr.shdr.sh_size.get() as u32));
        }
    }
    // Borrow the parsed Btfs for the merge.
    let parsed: Vec<&Btf> = inputs_btf.iter().map(|ib| &ib.btf).collect();
    let metas = if btf_members.len() > 1 {
        match merge_btf(&parsed, &var_maps_refs, &merged_sections) {
            Ok(result) => {
                let len = result.data.len();
                let idx = output_sec_id(ctx, b".BTF");
                let osec = &mut ctx.output_sections[idx];
                osec.btf_data = Some(result.data);
                osec.hdr.shdr.sh_size.set(len as u64);
                // The DATASEC varinfo offsets are baked into the merged type
                // table (see `append_consolidated_datasecs`), so the .rel.BTF
                // relocations are no longer needed. Clearing each input
                // .BTF's relocation table leaves the output .rel.BTF empty,
                // and compute_section_headers drops empty chunks. This
                // matches libbpf's own linker, which bakes the offsets and
                // drops .rel.BTF; libbpf's loader ignores .rel.BTF anyway.
                for &m in &btf_members {
                    let isec = ctx.input_section(m);
                    if isec.relsec_idx().is_none() {
                        continue;
                    }
                    ctx.input_section_mut(m).clear_relsec();
                }
                result.metas
            }
            Err(msg) => {
                warn!("skipping BTF merge: {msg}; the output .BTF will be invalid");
                return;
            }
        }
    } else {
        // Single input: no merge happened, so type IDs are unchanged.
        // `type_map: None` signals `remap_ty` to return IDs as-is.
        vec![InputMeta {
            type_map: None,
            str_base: 0,
        }]
    };

    if btf_ext_members.is_empty() {
        return;
    }

    // Match each `.BTF.ext` member to the `.BTF` member of the same input
    // file. A compiler always emits both sections together, so a mismatch
    // means the input was modified by hand; its `.BTF.ext` references
    // cannot be resolved.
    let mut ext_plan: Vec<(InputSectionId, usize)> = Vec::with_capacity(btf_ext_members.len());
    for &m in &btf_ext_members {
        let isec = ctx.input_section(m);
        let file = &ctx.objs[isec.file.index()];
        match btf_members.iter().position(|&bm| ctx.input_section(bm).file == isec.file) {
            Some(btf_idx) => ext_plan.push((m, btf_idx)),
            None => {
                warn!(
                    "skipping BTF.ext merge: {} has .BTF.ext without .BTF",
                    file.base.filename
                );
                return;
            }
        }
    }
    let ext_metas: Vec<InputMeta> = ext_plan.iter().map(|&(_, i)| metas[i].clone()).collect();
    let ext_inputs: Vec<&[u8]> = ext_plan.iter().map(|&(m, _)| ctx.input_section(m).contents()).collect();
    let section_shift = |ext_idx: usize, sec_name_off: u32| -> u32 {
        if sec_name_off == 0 {
            return 0;
        }
        let btf_idx = ext_plan[ext_idx].1;
        let in_btf = &inputs_btf[btf_idx];
        // Resolve the program-section name through the input's BTF strtab.
        let Some(name) = in_btf.btf.string_at(sec_name_off).ok().map(|s| s.into_owned()) else {
            return 0;
        };
        // Find the merged placement of that section for this input.
        in_btf.sec_offsets.get(&name).copied().unwrap_or(0)
    };
    match merge_btf_ext(&ext_inputs, &ext_metas, le, &section_shift) {
        Ok(data) => {
            let len = data.len();
            let idx = output_sec_id(ctx, b".BTF.ext");
            let osec = &mut ctx.output_sections[idx];
            osec.btf_data = Some(data);
            osec.hdr.shdr.sh_size.set(len as u64);
            // The insn_off shift is baked in, so the .rel.BTF.ext
            // relocations are no longer needed. Clearing each input
            // .BTF.ext's relocation table leaves the output
            // .rel.BTF.ext empty, and compute_section_headers drops
            // empty chunks.
            for &(m, _) in &ext_plan {
                let isec = ctx.input_section(m);
                if isec.relsec_idx().is_none() {
                    continue;
                }
                ctx.input_section_mut(m).clear_relsec();
            }
        }
        Err(msg) => {
            warn!(
                "skipping BTF.ext merge: {msg}; the output .BTF.ext will be invalid"
            );
        }
    }
}

/// The `OutputSectionId` of the output section with the given name. Only
/// called from `merge_btf_sections`, which has already confirmed the section
/// exists.
fn output_sec_id<E: Target>(ctx: &Context<E>, name: &[u8]) -> usize {
    ctx.chunks
        .iter()
        .find(|&&id| ctx.chunk_header(id).name == name)
        .map(|&id| {
            let ChunkId::Output(id) = id else {
                panic!();
            };
            id.index()
        })
        .expect("output section not found")
}

#[cfg(test)]
mod tests {
    use super::*;
    use aya_obj::btf::{Int, IntEncoding, Var, VarLinkage};

    /// A BTF with a single `int` type.
    fn make_int_btf() -> Btf {
        let mut b = Btf::new();
        let n = b.add_string("int");
        b.add_type(BtfType::Int(Int::new(n, 4, IntEncoding::Signed, 0)));
        b
    }

    /// A BTF with INT (id 1), VAR "g" (id 2, type=1), and a DATASEC `sec`
    /// (id 3). When `one_var` is true the DATASEC has one varinfo
    /// {type=2, offset=0, size=4} and size 8; otherwise it is empty (vlen=0,
    /// size=0). This mirrors the real compiler scenario libbpf's `has_btf`
    /// comment describes: a section with a DATASEC BTF type but zero
    /// variables.
    fn make_btf_with_datasec(sec: &str, one_var: bool) -> Btf {
        let mut b = Btf::new();
        let n_int = b.add_string("int");
        b.add_type(BtfType::Int(Int::new(n_int, 4, IntEncoding::Signed, 0)));
        let n_g = b.add_string("g");
        let g_id = b.add_type(BtfType::Var(Var::new(n_g, 1, VarLinkage::Static)));
        let n_sec = b.add_string(sec);
        let entries = if one_var {
            vec![DataSecEntry { btf_type: g_id, offset: 0, size: 4 }]
        } else {
            vec![]
        };
        b.add_type(BtfType::DataSec(DataSec::new(n_sec, entries, if one_var { 8 } else { 0 })));
        b
    }

    fn empty_var_maps() -> InputVarMaps {
        InputVarMaps { sec_offsets: HashMap::new(), var_offsets: HashMap::new() }
    }

    #[test]
    fn test_merge_single() {
        let btf = make_int_btf();
        let empty = empty_var_maps();
        let empty_sizes: Vec<(String, u32)> = Vec::new();
        let result = merge_btf(&[&btf], &[&empty], &empty_sizes).unwrap();
        // The merged result should be parseable and have 1 type.
        assert_eq!(result.type_count, 1);
        let reparsed = Btf::parse(&result.data, Endianness::Little).unwrap();
        assert_eq!(reparsed.types().count() - 1, 1);
    }

    #[test]
    fn test_merge_two() {
        let btf1 = make_int_btf();
        let btf2 = make_int_btf();
        let empty1 = empty_var_maps();
        let empty2 = empty_var_maps();
        let empty_sizes: Vec<(String, u32)> = Vec::new();
        let result = merge_btf(&[&btf1, &btf2], &[&empty1, &empty2], &empty_sizes).unwrap();
        assert_eq!(result.type_count, 2);
        let reparsed = Btf::parse(&result.data, Endianness::Little).unwrap();
        assert_eq!(reparsed.types().count() - 1, 2);
    }

    #[test]
    fn test_empty_datasec_size0_section_skipped() {
        // Single input: INT, VAR "g", empty DATASEC ".rodata". The merged
        // output lists only ".rodata" (size 0). libbpf would emit a DATASEC
        // for it (has_btf=true, vlen=0), but the kernel rejects a size-0
        // DATASEC, so mold skips it. The merged type count should be 2
        // (INT + VAR); the DATASEC is dropped and not re-emitted.
        let btf = make_btf_with_datasec(".rodata", false);
        let mut sec_offsets = HashMap::new();
        sec_offsets.insert(".rodata".to_string(), 0u32);
        let imap = InputVarMaps { sec_offsets, var_offsets: HashMap::new() };
        let merged = vec![(".rodata".to_string(), 0u32)];
        let result = merge_btf(&[&btf], &[&imap], &merged).unwrap();
        assert_eq!(result.type_count, 2, "INT + VAR, no re-emitted DATASEC");
        let reparsed = Btf::parse(&result.data, Endianness::Little).unwrap();
        assert_eq!(reparsed.types().count() - 1, 2);
    }

    #[test]
    fn test_empty_datasec_does_not_create_second_datasec() {
        // Two inputs, both with a ".data" DATASEC: input 1 also has an
        // empty ".rodata" DATASEC (size 0), input 2 does not. The merged
        // output has one consolidated ".data" DATASEC (size 8, 1 varinfo)
        // and no ".rodata" DATASEC (size-0 skip). The merged type count is
        // 5: input 1 INT(1) + VAR(2) [its .data DATASEC dropped], input 2
        // INT(3) + VAR(4), and the consolidated .data DATASEC(5).
        let btf1 = make_btf_with_datasec(".data", true);
        let btf2 = make_btf_with_datasec(".rodata", false);
        // Input 1: ".data" base 0, "g" at offset 0.
        let mut sec1 = HashMap::new();
        sec1.insert(".data".to_string(), 0u32);
        let mut vo1 = HashMap::new();
        vo1.insert((".data".to_string(), "g".to_string()), 0u32);
        let imap1 = InputVarMaps { sec_offsets: sec1, var_offsets: vo1 };
        // Input 2: ".data" base 0 (no var), ".rodata" base 0 (no var).
        let mut sec2 = HashMap::new();
        sec2.insert(".data".to_string(), 0u32);
        sec2.insert(".rodata".to_string(), 0u32);
        let imap2 = InputVarMaps { sec_offsets: sec2, var_offsets: HashMap::new() };
        let merged = vec![(".data".to_string(), 8u32), (".rodata".to_string(), 0u32)];
        let result = merge_btf(&[&btf1, &btf2], &[&imap1, &imap2], &merged).unwrap();
        // 4 non-DATASEC types (INT, VAR, INT, VAR) + 1 consolidated .data
        // DATASEC. The empty .rodata DATASEC is skipped (size 0).
        assert_eq!(result.type_count, 5, "4 types + 1 consolidated .data DATASEC");
        let reparsed = Btf::parse(&result.data, Endianness::Little).unwrap();
        // Find the single DATASEC in the merged table and verify it.
        let mut datasecs = 0usize;
        let mut last_datasec: Option<&DataSec> = None;
        for ty in reparsed.types() {
            if let BtfType::DataSec(d) = ty {
                datasecs += 1;
                last_datasec = Some(d);
            }
        }
        assert_eq!(datasecs, 1, "exactly one consolidated DATASEC (.data)");
        let d = last_datasec.unwrap();
        assert_eq!(reparsed.string_at(d.name_offset).unwrap(), ".data");
        assert_eq!(d.size, 8, "DATASEC size is the merged section size");
        assert_eq!(d.entries.len(), 1, "one varinfo in the consolidated .data DATASEC");
        assert_eq!(d.entries[0].offset, 0, "var offset baked from symtab");
        // Merged IDs: input 1 INT->1, VAR->2 (its DATASEC dropped); input 2
        // INT->3, VAR->4 (its DATASEC dropped); consolidated .data DATASEC->5.
        assert_eq!(d.entries[0].btf_type, 2, "var type remapped to merged ID (input 1 VAR -> id 2)");
    }
}
