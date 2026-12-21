//! Debug information (DBI) stream. It relates each module to its source
//! files, its local CodeView stream and its contributions to the PE image.

use std::path::Path;

use hashbrown::HashMap;
use mold_common::bytes::cstr_at;
use mold_common::endian::{write_ul16, write_ul32};
use rayon::prelude::*;

use crate::coff::{IMAGE_SCN_MEM_EXECUTE, IMAGE_SCN_MEM_READ, IMAGE_SCN_MEM_WRITE, SectionHeader};

use super::names::Names;
use super::symbols::ModuleData;
use super::{
    Contribution, GLOBALS, MODULES, Module, PUBLICS, SECTIONS, SYMBOLS, WriteBytes, absolute_path,
};

const LINKER_NAME: &[u8] = b"* Linker *";

fn record(out: &mut Vec<u8>, kind: u16, f: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.u16(0);
    out.u16(kind);
    f(out);
    out.align4();
    let len = out.len() - start - 2;
    write_ul16(&mut out[start..], len as u16);
}

// The linker is the final module in the PDB. It has no source files.
// Its symbols describe the linker itself and the output sections.
pub(super) fn linker(path: &[u8], sections: &[SectionHeader], root: Option<&Path>) -> ModuleData {
    let mut data = ModuleData::default();
    let out = &mut data.stream;
    out.u32(4); // CodeView C13 signature

    record(out, 0x1101, |out| {
        // S_OBJNAME
        out.u32(0);
        out.cstring(LINKER_NAME);
    });
    record(out, 0x113c, |out| {
        // S_COMPILE3
        out.u32(7); // CV_CFL_LINK
        out.u16(0xd0); // CV_CFL_X64
        out.extend_from_slice(&[0; 8]); // frontend version
        // WinDbg uses this version to decide whether local variables
        // are available. Advertise a compatible MSVC 14.x backend.
        for n in [14, 10, 25019, 0] {
            out.u16(n);
        }
        out.cstring(b"mold");
    });
    let cwd = root.map(|p| p.as_os_str().as_encoded_bytes()).unwrap_or_default();
    let exe = absolute_path(b"mold", root);
    if path.len() + cwd.len() + exe.len() < 0xff00 - 32 {
        record(out, 0x113d, |out| {
            // S_ENVBLOCK
            out.push(0);
            out.cstring(b"cwd");
            out.cstring(cwd);
            out.cstring(b"exe");
            out.cstring(&exe);
            out.cstring(b"pdb");
            out.cstring(path);
            out.push(0);
        });
    }

    let align =
        sections.iter().map(|s| s.virtual_address.get().trailing_zeros()).min().unwrap_or(12);
    for (i, s) in sections.iter().enumerate() {
        let name = cstr_at(&s.name, 0);
        let index = i as u16 + 1;
        record(out, 0x1136, |out| {
            // S_SECTION
            out.u16(index);
            out.u16(align as u16);
            out.u32(s.virtual_address.get());
            out.u32(s.virtual_size.get());
            out.u32(s.characteristics.get());
            out.cstring(name);
        });
        record(out, 0x1137, |out| {
            // S_COFFGROUP
            out.u32(s.virtual_size.get());
            out.u32(s.characteristics.get());
            out.u32(0);
            out.u16(index);
            out.cstring(name);
        });
    }
    data.sym_bytes = out.len() as u32;
    out.u32(0); // no global references
    data
}

pub(super) fn has_stream(data: &ModuleData) -> bool {
    data.sym_bytes > 4 || data.c13_bytes != 0
}

const RECORD_SIZE: usize = 28;

fn contribution(c: &Contribution, index: u16) -> [u8; RECORD_SIZE] {
    let mut bytes = [0; RECORD_SIZE];
    write_ul16(&mut bytes, c.section);
    write_ul32(&mut bytes[4..], c.offset);
    write_ul32(&mut bytes[8..], c.size);
    write_ul32(&mut bytes[12..], c.characteristics);
    write_ul16(&mut bytes[16..], index);
    // Data and relocation CRCs are only needed for incremental links.
    bytes
}

fn module_info(
    modules: &[Module<'_>],
    data: &[ModuleData],
    pdb_name: u32,
    root: Option<&Path>,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut next = MODULES;
    for (i, d) in data.iter().enumerate() {
        let m = modules.get(i);
        let first = m.and_then(|m| m.contributions.iter().find(|c| c.size > 0));
        out.u32(i as u32);
        if let Some(c) = first {
            out.extend_from_slice(&contribution(c, i as u16));
        } else {
            let none =
                Contribution { section: u16::MAX, offset: 0, size: u32::MAX, characteristics: 0 };
            out.extend_from_slice(&contribution(&none, u16::MAX));
        }
        out.u16(0); // flags
        if has_stream(d) {
            out.u16(next);
            out.u32(d.sym_bytes);
            next += 1;
        } else {
            out.u16(u16::MAX);
            out.u32(0);
        }
        out.u32(0); // no C11
        out.u32(d.c13_bytes);
        let file_count =
            u16::try_from(d.files().len()).map_err(|_| "too many files in a PDB module")?;
        out.u16(file_count);
        out.u16(0);
        out.u32(0);
        out.u32(0);
        if let Some(m) = m {
            out.u32(0);
            let path = absolute_path(m.archive.unwrap_or(m.name), root);
            out.cstring(if m.archive.is_some() { m.name } else { &path });
            out.cstring(&path);
        } else {
            out.u32(pdb_name);
            out.cstring(LINKER_NAME);
            out.cstring(b"");
        }
        out.align4();
    }
    Ok(out)
}

fn contributions<'a>(modules: &'a [Module<'_>]) -> Vec<(u16, &'a Contribution)> {
    let total = modules.iter().map(|m| m.contributions.len()).sum();
    let mut records = Vec::with_capacity(total);
    for (i, m) in modules.iter().enumerate() {
        records.extend(m.contributions.iter().filter(|c| c.size > 0).map(|c| (i as u16, c)));
    }
    // The debugger locates a module given an address by binary search.
    records.par_sort_unstable_by_key(|(i, c)| (c.section, c.offset, *i));
    records
}

fn section_map(sections: &[SectionHeader]) -> Vec<u8> {
    let mut out = Vec::new();
    let count = sections.len() as u16 + 1;
    out.u16(count);
    out.u16(count);
    let mut add = |index: u16, flags: u16, len: u32| {
        out.u16(flags);
        out.u16(0); // overlay
        out.u16(0); // group
        out.u16(index);
        out.u16(u16::MAX); // no section name
        out.u16(u16::MAX); // no class name
        out.u32(0); // offset
        out.u32(len);
    };

    for (i, header) in sections.iter().enumerate() {
        let mut flags = 0x108; // a 32-bit segment with a selector
        for (bit, attr) in
            [(1, IMAGE_SCN_MEM_READ), (2, IMAGE_SCN_MEM_WRITE), (4, IMAGE_SCN_MEM_EXECUTE)]
        {
            if header.characteristics.get() & attr != 0 {
                flags |= bit;
            }
        }
        add(i as u16 + 1, flags, header.virtual_size.get());
    }
    add(count, 0x208, u32::MAX); // absolute symbols
    out
}

fn file_info(modules: &[ModuleData]) -> Vec<u8> {
    let mut out = Vec::new();
    out.u16(modules.len() as u16);
    out.u16(0);
    for i in 0..modules.len() {
        out.u16(i as u16);
    }
    for m in modules {
        out.u16(m.files().len() as u16);
    }

    // DBI has a private string table starting at offset 0, unlike /names.
    let mut names = Vec::new();
    let mut offsets = HashMap::new();
    for m in modules {
        for path in m.files() {
            let pos = offsets.entry(path).or_insert_with(|| {
                let start = names.len();
                names.cstring(path);
                start as u32
            });
            out.u32(*pos);
        }
    }
    write_ul16(&mut out[2..], offsets.len().min(u16::MAX as usize) as u16);
    out.extend_from_slice(&names);
    out.align4();
    out
}

pub(super) fn build(
    path: &[u8],
    machine: u16,
    root: Option<&Path>,
    sections: &[SectionHeader],
    modules: &[Module<'_>],
    data: &[ModuleData],
) -> Result<Vec<u8>, String> {
    let mut names = Names::new();
    let pdb_name = names.insert(path);
    let names = names.finish();

    let (records, (info, files)) = rayon::join(
        || contributions(modules),
        || rayon::join(|| module_info(modules, data, pdb_name, root), || file_info(data)),
    );
    let info = info?;
    let map = section_map(sections);
    let size = if records.is_empty() { 0 } else { 4 + RECORD_SIZE * records.len() };

    // Describe the consecutive substreams in the fixed 64-byte DBI header.
    let mut header = Vec::with_capacity(64);
    header.u32(u32::MAX);
    header.u32(19990903); // VC70
    header.u32(1); // age
    header.u16(GLOBALS);
    header.u16(0x8e0b); // compatible with MSVC 14.11
    header.u16(PUBLICS);
    header.u16(0);
    header.u16(SYMBOLS);
    header.u16(0);
    for len in [info.len(), size, map.len(), files.len()] {
        header.u32(i32::try_from(len).map_err(|_| "DBI substream exceeds 2 GiB")? as u32);
    }
    header.u32(0); // type server map
    header.u32(0); // MFC type server index
    header.u32(22); // optional debug header
    header.u32(names.len() as u32);
    header.u16(0); // flags
    header.u16(machine);
    header.u32(0);
    debug_assert_eq!(header.len(), 64);

    // Apart from the section contributions these substreams are small.
    // Write the contribution array directly into the final stream.
    let len = header.len() + info.len() + size + map.len() + files.len() + names.len() + 22;
    if len >= u32::MAX as usize {
        return Err("DBI stream exceeds 4 GiB".into());
    }
    let mut out = vec![0; len];
    out[..64].copy_from_slice(&header);
    let (info_buf, rest) = out[64..].split_at_mut(info.len());
    info_buf.copy_from_slice(&info);
    let (contrib_buf, mut rest) = rest.split_at_mut(size);
    if !records.is_empty() {
        write_ul32(contrib_buf, 0xeffe_0000 + 19970605); // DBI section contributions version 60
        contrib_buf[4..].par_chunks_exact_mut(RECORD_SIZE).zip(records).for_each(
            |(buf, (i, c))| {
                buf.copy_from_slice(&contribution(c, i));
            },
        );
    }
    for stream in [map, files, names] {
        rest.split_off_mut(..stream.len()).unwrap().copy_from_slice(&stream);
    }
    // The sixth stream in the optional debug header has the PE section headers.
    rest.fill(0xff);
    write_ul16(&mut rest[10..], SECTIONS);
    Ok(out)
}
