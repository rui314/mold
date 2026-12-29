//! An object can have many .debug$S sections, e.g. one per COMDAT. Each
//! contains a sequence of tagged subsections. A PDB module stream instead
//! starts with all the symbol records, followed by the C13 subsections
//! (line numbers, inlinees and file checksums) and a global reference list.
//!
//! Walk the records twice. First measure each module and collect its
//! globals and file names. Once the MSF layout and /names offsets are
//! known, write the local records directly to the module stream. Both
//! passes use the same rules for dropping records and adjusting offsets.
//! Only a record's segment tells us whether it survives. Save that
//! field during measurement and relocate the rest as we copy the record.

use std::borrow::Cow;
use std::path::Path;

use hashbrown::HashSet;
use mold_common::bytes::split_once;
use mold_common::cityhash;
use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};
use rayon::prelude::*;

use crate::coff::{FrameData, Reloc, records_from_bytes};
use crate::input_sections::SectionId;

use super::type_records::numeric_size;
use super::types::TypeMap;
use super::{Relocate, append_path};

const C13: u32 = 4;
const SYMBOLS: u32 = 0xf1;
const LINES: u32 = 0xf2;
const STRING_TABLE: u32 = 0xf3;
const FILE_CHECKSUMS: u32 = 0xf4;
const FRAME_DATA: u32 = 0xf5;
const INLINEE_LINES: u32 = 0xf6;

const S_END: u16 = 0x0006;
const S_THUNK32: u16 = 0x1102;
const S_BLOCK32: u16 = 0x1103;
const S_LABEL32: u16 = 0x1105;
const S_REGISTER: u16 = 0x1106;
const S_CONSTANT: u16 = 0x1107;
const S_UDT: u16 = 0x1108;
const S_BPREL32: u16 = 0x110b;
const S_LDATA32: u16 = 0x110c;
const S_GDATA32: u16 = 0x110d;
const S_LPROC32: u16 = 0x110f;
const S_GPROC32: u16 = 0x1110;
const S_REGREL32: u16 = 0x1111;
const S_LTHREAD32: u16 = 0x1112;
const S_GTHREAD32: u16 = 0x1113;
const S_PROCREF: u16 = 0x1125;
const S_LPROCREF: u16 = 0x1127;
const S_SEPCODE: u16 = 0x1132;
const S_CALLSITEINFO: u16 = 0x1139;
const S_LOCAL: u16 = 0x113e;
const S_LPROC32_ID: u16 = 0x1146;
const S_GPROC32_ID: u16 = 0x1147;
const S_BUILDINFO: u16 = 0x114c;
const S_INLINESITE: u16 = 0x114d;
const S_INLINESITE_END: u16 = 0x114e;
const S_PROC_ID_END: u16 = 0x114f;
const S_FILESTATIC: u16 = 0x1153;
const S_CALLEES: u16 = 0x115a;
const S_CALLERS: u16 = 0x115b;
const S_INLINESITE2: u16 = 0x115d;
const S_HEAPALLOCSITE: u16 = 0x115e;
const S_INLINEES: u16 = 0x1168;
const S_REGREL32_INDIR: u16 = 0x1171;

// Most COFF producers already sort relocations by offset. For others
// sort a private copy once. Ties keep their original application order.
pub struct DebugSection<'a> {
    id: SectionId,
    data: &'a [u8],
    relocs: Cow<'a, [Reloc]>,
}

impl<'a> DebugSection<'a> {
    pub fn new(id: SectionId, data: &'a [u8], relocs: &'a [Reloc]) -> Self {
        let mut relocs = Cow::Borrowed(relocs);
        if !relocs.is_sorted_by_key(|r| r.offset.get()) {
            relocs.to_mut().sort_by_key(|r| r.offset.get());
        }
        Self { id, data, relocs }
    }
}

// Each subsection and each record has a contiguous run of relocations.
// Walk them in input order even when records move to a different stream.
#[derive(Clone, Copy)]
struct Relocations<'a> {
    id: SectionId,
    base: usize,
    entries: &'a [Reloc],
    apply: &'a Relocate<'a>,
}

impl Relocations<'_> {
    fn take(&mut self, size: usize) -> Self {
        let end = self.base + size;
        let n = self.entries.iter().take_while(|r| (r.offset.get() as usize) < end).count();
        let (entries, rest) = self.entries.split_at(n);
        let result = Self { entries, ..*self };
        self.base = end;
        self.entries = rest;
        result
    }

    fn write(self, dst: &mut [u8], segment: Option<(usize, u16)>) {
        if let Some((pos, value)) = segment {
            write_ul16(&mut dst[pos..], value);
        }
        for rel in self.entries {
            let pos = rel.offset.get() as usize - self.base;
            if !matches!(segment, Some((i, _)) if pos == i) {
                (self.apply)(self.id, rel, &mut dst[pos..]);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ModuleData<'a> {
    // Only the synthetic linker module has no input to read at write time.
    pub linker: Vec<u8>,
    pub sym_bytes: u32,
    pub c13_bytes: u32,
    global_records: Vec<u8>,
    globals: Vec<Global<'a>>,
    segments: Vec<u16>,
    strings: StringFixups,
    pub num_files: usize,
    pub frames: Vec<(FrameData, &'a [u8])>,
}

// Large C++ programs reference millions of source files across all their
// modules. Pack the names into a single buffer per module. Each fixup is
// just the location of a u32 in the stream and the end of the name in
// bytes. Its start is implicit in the order in which we store the names.
#[derive(Default)]
struct StringFixups {
    bytes: Vec<u8>,
    fixups: Vec<(u32, u32)>,
}

impl StringFixups {
    fn push(&mut self, pos: usize, name: &[u8], root: Option<&Path>) -> Result<()> {
        append_path(&mut self.bytes, name, root);
        self.fixups.push((offset(pos)?, offset(self.bytes.len())?));
        Ok(())
    }
}

// The procedure name in a reference is already in .debug$S. Only
// the records that need relocation or remapping require a private copy.
enum Global<'a> {
    Procedure { offset: u32, module: u16, kind: u16, name: &'a [u8] },
    Record { offset: u32, name_offset: u16, name_len: u16 },
}

pub(super) enum GlobalRecord<'a> {
    Procedure { kind: u16, module: u16, offset: u32 },
    Bytes(&'a [u8]),
}

impl GlobalRecord<'_> {
    pub fn size(&self, name: &[u8]) -> usize {
        match self {
            Self::Procedure { .. } => (14 + name.len() + 1).next_multiple_of(4),
            Self::Bytes(data) => data.len(),
        }
    }

    pub fn write(self, name: &[u8], buf: &mut [u8]) {
        match self {
            Self::Procedure { kind, module, offset } => {
                let len = buf.len();
                write_ul16(buf, (len - 2) as u16);
                write_ul16(&mut buf[2..], kind);
                // The checksum, terminating zero and padding are already zero.
                write_ul32(&mut buf[8..], offset);
                write_ul16(&mut buf[12..], module);
                buf[14..14 + name.len()].copy_from_slice(name);
            }
            Self::Bytes(data) => buf.copy_from_slice(data),
        }
    }
}

type Result<T> = std::result::Result<T, &'static str>;

fn string(table: &[u8], offset: usize) -> Result<&[u8]> {
    let bytes = table.get(offset..).ok_or("string index out of bounds")?;
    let (name, _) = split_once(bytes, 0).ok_or("unterminated string")?;
    Ok(name)
}

fn offset(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| "module stream too large")
}

// Record offsets below include the CodeView length and kind, four bytes in
// all. Object records need not be aligned. A PDB includes padding in the
// length of each symbol, so all references must use the new offsets.
fn write_symbol(
    kind: u16,
    sym: &[u8],
    out: &mut [u8],
    types: &TypeMap,
    relocs: Relocations,
    segment: Option<(usize, u16)>,
) -> Result<()> {
    // The module and GSI both use the aligned record length.
    out[4..sym.len()].copy_from_slice(&sym[4..]);
    relocs.write(&mut out[..sym.len()], segment);
    write_ul16(out, (out.len() - 2) as u16);
    write_ul16(&mut out[2..], kind);
    out[sym.len()..].fill(0);
    remap_types(kind, &mut out[..sym.len()], types)
}

// A procedure in the object may refer to a function ID. In a PDB a
// procedure refers to the type that the ID record names. Inline sites
// and the various call lists keep their ID references in the IPI stream.
fn remap_types(kind: u16, buf: &mut [u8], types: &TypeMap) -> Result<()> {
    let (pos, is_id) = match kind {
        S_GPROC32_ID | S_LPROC32_ID => {
            let kind = if kind == S_GPROC32_ID { S_GPROC32 } else { S_LPROC32 };
            write_ul16(&mut buf[2..], kind);
            let field = buf.get_mut(28..32).ok_or("short procedure")?;
            write_ul32(field, types.function_type(read_ul32(field)));
            return Ok(());
        }
        S_PROC_ID_END => {
            write_ul16(&mut buf[2..], S_END);
            return Ok(());
        }
        S_LPROC32 | S_GPROC32 => (28, false),
        S_REGISTER | S_UDT | S_CONSTANT | S_LDATA32 | S_GDATA32 | S_LTHREAD32 | S_GTHREAD32
        | S_LOCAL | S_FILESTATIC => (4, false),
        S_BPREL32 | S_REGREL32 | S_REGREL32_INDIR => (8, false),
        S_CALLSITEINFO | S_HEAPALLOCSITE => (12, false),
        S_BUILDINFO => (4, true),
        S_INLINESITE | S_INLINESITE2 => (12, true),
        S_CALLEES | S_CALLERS | S_INLINEES => {
            let count = read_ul32(buf.get(4..8).ok_or("short function list")?) as usize;
            let (ids, _) = buf[8..].as_chunks_mut::<4>();
            for field in ids.get_mut(..count).ok_or("short function list")? {
                *field = types.id(u32::from_le_bytes(*field)).to_le_bytes();
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    let field = buf.get_mut(pos..pos + 4).ok_or("short symbol record")?;
    let index = read_ul32(field);
    write_ul32(field, if is_id { types.id(index) } else { types.ty(index) });
    Ok(())
}

// A discarded contribution has a null segment. Its non-COMDAT debug
// records may still be present in a shared .debug$S, e.g. for static data.
fn segment_position(kind: u16) -> Option<usize> {
    Some(match kind {
        S_LPROC32 | S_GPROC32 | S_LPROC32_ID | S_GPROC32_ID => 36,
        S_LDATA32 | S_GDATA32 | S_LTHREAD32 | S_GTHREAD32 => 12,
        S_BLOCK32 | S_THUNK32 => 20,
        S_SEPCODE => 28,
        S_LABEL32 | S_CALLSITEINFO | S_HEAPALLOCSITE => 8,
        _ => return None,
    })
}

fn opens_scope(kind: u16) -> bool {
    matches!(
        kind,
        S_LPROC32
            | S_GPROC32
            | S_LPROC32_ID
            | S_GPROC32_ID
            | S_BLOCK32
            | S_THUNK32
            | S_SEPCODE
            | S_INLINESITE
            | S_INLINESITE2
    )
}

fn global_record(records: &[u8], offset: u32) -> &[u8] {
    let data = &records[offset as usize..];
    &data[..2 + read_ul16(data) as usize]
}

impl<'input> ModuleData<'input> {
    // A single relocated RVA precedes the array of frame records. Each
    // record starts at an offset from that RVA and describes how to
    // unwind the stack until the next change to the frame.
    fn read_frames(
        &mut self,
        data: &[u8],
        strings: &'input [u8],
        mut relocs: Relocations,
    ) -> Result<()> {
        let (base, records) = data.split_first_chunk::<4>().ok_or("short frame data")?;
        if !records.len().is_multiple_of(size_of::<FrameData>()) {
            return Err("incomplete frame record");
        }
        let mut rva = *base;
        relocs.take(4).write(&mut rva, None);
        let rva = read_ul32(&rva);
        if rva == 0 {
            return Ok(());
        }
        for mut frame in records_from_bytes::<FrameData>(records).iter().copied() {
            frame.rva.set(rva.wrapping_add(frame.rva.get()));
            let program = string(strings, frame.frame_func.get() as usize)?;
            self.frames.push((frame, program));
        }
        Ok(())
    }

    // Reuse each end offset for the final /names offset. Only the
    // checksum subsection, which comes last, also refers to DBI files.
    pub fn fix_strings<'a>(
        &'a mut self,
        mut insert: impl FnMut(&'a [u8], bool) -> u32,
    ) -> &'a mut [(u32, u32)] {
        let first_file = self.strings.fixups.len() - self.num_files;
        let mut start = 0;
        for (i, (_, end)) in self.strings.fixups.iter_mut().enumerate() {
            let name = &self.strings.bytes[start..*end as usize];
            start = *end as usize;
            *end = insert(name, i >= first_file);
        }
        &mut self.strings.fixups
    }

    // Divide the work by number of records, keeping whole modules
    // in input order. Small inputs use one batch to avoid a merge.
    pub fn batches(
        modules: &mut [Self],
        minimum: usize,
        count: impl Fn(&Self) -> usize,
    ) -> Vec<&mut [Self]> {
        let mut remaining: usize = modules.iter().map(&count).sum();
        let target = remaining.div_ceil(rayon::current_num_threads()).max(minimum);
        let mut batches = Vec::new();
        let mut rest = modules;
        while remaining > target {
            let mut n = 0;
            let mut len = 0;
            while n < target {
                n += count(&rest[len]);
                len += 1;
            }
            if n == remaining {
                break;
            }
            batches.push(rest.split_off_mut(..len).unwrap());
            remaining -= n;
        }
        batches.push(rest);
        batches
    }

    // Compare the entire record after relocation and type remapping.
    // The same name can denote different types or constant values.
    pub fn deduplicate(modules: &mut [Self]) {
        const SHARDS: usize = 64;

        let batches = Self::batches(modules, 16384, |m| m.globals.len());
        let multiple = batches.len() > 1;

        // Remove common records within each batch before distributing
        // the survivors by hash. A name always follows the record header,
        // so a zero name offset can mark a duplicate until we compact.
        let batches: Vec<_> = batches
            .into_par_iter()
            .map(|batch| {
                let mut bins = [const { Vec::new() }; SHARDS];
                let mut seen = HashSet::new();
                for m in batch {
                    for g in &mut m.globals {
                        let Global::Record { offset, name_offset, .. } = g else { continue };
                        let data = global_record(&m.global_records, *offset);
                        if !matches!(read_ul16(&data[2..]), S_UDT | S_CONSTANT) {
                            continue;
                        }
                        if !seen.insert(data) {
                            *name_offset = 0;
                        } else if multiple {
                            bins[cityhash::hash(data) as usize % SHARDS].push((data, name_offset));
                        }
                    }
                }
                bins
            })
            .collect();

        // Move just the vector headers. Each shard visits its batches in
        // input order, so the first copy wins regardless of thread count.
        if multiple {
            let mut shards: [_; SHARDS] =
                std::array::from_fn(|_| Vec::with_capacity(batches.len()));
            for batch in batches {
                for (shard, bin) in shards.iter_mut().zip(batch) {
                    shard.push(bin);
                }
            }
            shards.into_par_iter().for_each(|shard| {
                let mut seen = HashSet::new();
                for (data, name_offset) in shard.into_iter().flatten() {
                    if !seen.insert(data) {
                        *name_offset = 0;
                    }
                }
            });
        }
        modules.par_iter_mut().for_each(|m| {
            m.globals.retain(|g| !matches!(g, Global::Record { name_offset: 0, .. }));
        });
    }

    pub fn globals(&self) -> impl ExactSizeIterator<Item = (&[u8], GlobalRecord<'_>)> {
        self.globals.iter().map(|g| match *g {
            Global::Procedure { offset, module, kind, name } => {
                (name, GlobalRecord::Procedure { kind, module, offset })
            }
            Global::Record { offset, name_offset, name_len } => {
                let data = global_record(&self.global_records, offset);
                let start = name_offset as usize;
                (&data[start..start + name_len as usize], GlobalRecord::Bytes(data))
            }
        })
    }

    pub fn size(&self) -> usize {
        self.sym_bytes as usize + self.c13_bytes as usize + 4
    }

    pub fn write(
        &self,
        symbols: &[DebugSection],
        types: &TypeMap,
        out: &mut [u8],
        relocate: &Relocate,
    ) -> Result<()> {
        debug_assert_eq!(out.len(), self.size());
        // File-scope statics are also in the GSI. Reuse their relocated
        // records so that we never apply their relocations twice.
        let mut statics = self.globals().filter_map(|(_, record)| match record {
            GlobalRecord::Bytes(bytes)
                if matches!(read_ul16(&bytes[2..]), S_LDATA32 | S_LTHREAD32) =>
            {
                Some(bytes)
            }
            _ => None,
        });
        let mut pass = Pass::Write { out, segments: &self.segments, statics: &mut statics };
        let sizes = pass.walk(symbols, types, relocate)?;
        debug_assert_eq!(sizes, (self.sym_bytes, self.c13_bytes));
        for &(pos, index) in &self.strings.fixups {
            write_ul32(&mut out[pos as usize..], index);
        }
        Ok(())
    }

    fn checksums(
        &mut self,
        mut data: &[u8],
        strings: &[u8],
        root: Option<&Path>,
        mut pos: usize,
    ) -> Result<()> {
        while !data.is_empty() {
            if data.len() < 6 {
                return Err("short checksum header");
            }
            let name = string(strings, read_ul32(data) as usize)?;
            self.strings.push(pos, name, root)?;
            self.num_files += 1;
            let size = (6 + data[4] as usize).next_multiple_of(4);
            data = data.get(size..).ok_or("short checksum")?;
            pos += size;
        }
        Ok(())
    }
}

pub(super) fn plan<'a>(
    symbols: &[DebugSection<'a>],
    module: u16,
    types: &TypeMap,
    root: Option<&Path>,
    relocate: &Relocate,
) -> Result<ModuleData<'a>> {
    let mut data = ModuleData::default();
    let mut pass = Pass::Measure { data: &mut data, module, root };
    (data.sym_bytes, data.c13_bytes) = pass.walk(symbols, types, relocate)?;
    Ok(data)
}

enum Pass<'a, 'input> {
    Measure { data: &'a mut ModuleData<'input>, module: u16, root: Option<&'a Path> },
    Write { out: &'a mut [u8], segments: &'a [u16], statics: &'a mut dyn Iterator<Item = &'a [u8]> },
}

impl<'input> Pass<'_, 'input> {
    // Only the segment determines whether a record survives. Resolve
    // this field once while measuring and save the final value, including
    // its addend and any synthetic segment for an absolute symbol.
    fn segment(&mut self, bytes: &[u8], pos: usize, relocs: Relocations) -> Result<u16> {
        match self {
            Self::Measure { data, .. } => {
                let mut field = *bytes
                    .get(pos..)
                    .and_then(|b| b.first_chunk::<2>())
                    .ok_or("missing symbol address")?;
                for rel in relocs.entries {
                    if rel.offset.get() as usize == relocs.base + pos {
                        (relocs.apply)(relocs.id, rel, &mut field);
                    }
                }
                let value = u16::from_le_bytes(field);
                data.segments.push(value);
                Ok(value)
            }
            Self::Write { segments, .. } => {
                Ok(*segments.split_off_first().ok_or("missing segment")?)
            }
        }
    }

    fn symbols(
        &mut self,
        mut data: &'input [u8],
        mut relocs: Relocations,
        types: &TypeMap,
        strings: &[u8],
        scopes: &mut Vec<usize>,
        mut pos: usize,
    ) -> Result<usize> {
        while !data.is_empty() {
            if data.len() < 4 {
                return Err("short symbol header");
            }
            let size = read_ul16(data) as usize + 2;
            if size < 4 || data.len() < size {
                return Err("invalid symbol length");
            }
            let (sym, rest) = data.split_at(size);
            data = rest;
            let record = relocs.take(size);
            let kind = read_ul16(&sym[2..]);
            let segment = if scopes.last() != Some(&0)
                && let Some(i) = segment_position(kind)
            {
                Some((i, self.segment(sym, i, record)?))
            } else {
                None
            };

            // A scope starts with two links, Parent and End. Both are
            // byte offsets from the start of this module stream. Record
            // Parent as we enter and patch End when we see its terminator.
            // Offset zero holds the C13 signature, so we can use zero on
            // the stack to discard a scope and all its nested scopes.
            let opening = opens_scope(kind);
            if matches!(kind, S_END | S_PROC_ID_END | S_INLINESITE_END) {
                let open = scopes.pop().ok_or("unmatched end of scope")?;
                if open == 0 {
                    continue;
                }
                if let Self::Write { out, .. } = self {
                    write_ul32(&mut out[open + 8..], pos as u32);
                }
            } else if scopes.last() == Some(&0) || matches!(segment, Some((_, 0 | 0xffff))) {
                if opening {
                    scopes.push(0);
                }
                continue;
            }

            let len = size.next_multiple_of(4);
            if len - 2 > u16::MAX as usize {
                return Err("symbol too long after alignment");
            }

            // File-scope statics occur in both streams. Other data
            // records and file-scope constants and UDTs move to the GSI.
            let global = match kind {
                S_GDATA32 | S_GTHREAD32 | S_PROCREF | S_LPROCREF => true,
                S_LDATA32 | S_LTHREAD32 | S_CONSTANT | S_UDT => scopes.is_empty(),
                _ => false,
            };
            if global {
                if let Self::Measure { data, .. } = self {
                    let start = data.global_records.len();
                    data.global_records.resize(start + len, 0);
                    let dst = &mut data.global_records[start..];
                    write_symbol(kind, sym, dst, types, record, segment)?;
                    // A global constant can itself carry relocations.
                    // Read its value and name from the completed record.
                    let sym = &dst[..size];
                    let name_pos = match kind {
                        S_UDT => 8,
                        S_CONSTANT => 8 + numeric_size(&sym[8..]).ok_or("invalid constant")?,
                        _ => 14,
                    };
                    let name = string(sym, name_pos)?;
                    data.globals.push(Global::Record {
                        offset: offset(start)?,
                        name_offset: name_pos as u16,
                        name_len: name.len() as u16,
                    });
                }
                if !matches!(kind, S_LDATA32 | S_LTHREAD32) {
                    continue;
                }
            }

            let end = pos.checked_add(len).ok_or("module stream too large")?;
            match self {
                Self::Measure { data, module, .. } => match kind {
                    S_GPROC32 | S_GPROC32_ID | S_LPROC32 | S_LPROC32_ID => {
                        let name = string(sym, 39)?;
                        let global = matches!(kind, S_GPROC32 | S_GPROC32_ID);
                        data.globals.push(Global::Procedure {
                            offset: offset(pos)?,
                            module: *module,
                            kind: if global { S_PROCREF } else { S_LPROCREF },
                            name,
                        });
                    }
                    S_FILESTATIC => {
                        // ModuleFilename retains its spelling even when
                        // /pdbsourcepath redirects source file paths.
                        let index = read_ul32(sym.get(8..12).ok_or("short file static")?);
                        data.strings.push(pos + 8, string(strings, index as usize)?, None)?;
                    }
                    _ => (),
                },
                Self::Write { out, statics, .. } => {
                    let buf = &mut out[pos..end];
                    if global {
                        buf.copy_from_slice(statics.next().ok_or("missing file static")?);
                    } else {
                        write_symbol(kind, sym, buf, types, record, segment)?;
                    }
                    if opening {
                        write_ul32(&mut buf[4..], scopes.last().copied().unwrap_or(0) as u32);
                    }
                }
            }
            if opening {
                scopes.push(pos);
            }
            pos = end;
        }
        if !scopes.is_empty() {
            return Err("unterminated symbol scope");
        }
        Ok(pos)
    }

    fn walk(
        &mut self,
        symbols: &[DebugSection<'input>],
        types: &TypeMap,
        relocate: &Relocate,
    ) -> Result<(u32, u32)> {
        // A module's string and checksum tables can appear after the
        // COMDAT sections that use them. Emit the checksums last so their
        // names occupy the tail of the fixups in DBI file order.
        let mut sections = Vec::new();
        let mut strings = &[][..];
        let mut checksums = None;
        for section in symbols {
            if section.data.is_empty() {
                continue;
            }
            let (magic, mut data) =
                section.data.split_at_checked(4).ok_or("short CodeView signature")?;
            if read_ul32(magic) != C13 {
                continue;
            }
            let mut relocs =
                Relocations { id: section.id, entries: &section.relocs, base: 0, apply: relocate };
            while !data.is_empty() {
                let (header, rest) = data.split_at_checked(8).ok_or("short subsection header")?;
                let kind = read_ul32(header);
                let size = read_ul32(&header[4..]) as usize;
                let body = rest.get(..size).ok_or("subsection extends past end of section")?;
                data = rest.get(size.next_multiple_of(4)..).unwrap_or_default();
                // Skip the signature, any padding, and the subsection header.
                let prefix = section.data.len() - rest.len() - relocs.base;
                relocs.take(prefix);
                let range = relocs.take(size);
                match kind {
                    STRING_TABLE => strings = body,
                    FILE_CHECKSUMS => checksums = Some((kind, body, range)),
                    SYMBOLS | LINES | FRAME_DATA | INLINEE_LINES => {
                        sections.push((kind, body, range))
                    }
                    _ => (),
                }
            }
        }

        if let Self::Measure { data, .. } = self
            && checksums.is_some()
        {
            data.strings.bytes.reserve_exact(strings.len());
        }
        if let Self::Write { out, .. } = self {
            write_ul32(out, C13);
        }
        let mut pos = 4;
        let mut scopes = Vec::new();
        for &(kind, data, relocs) in &sections {
            if kind == SYMBOLS {
                pos = self.symbols(data, relocs, types, strings, &mut scopes, pos)?;
            }
        }
        let sym_bytes = offset(pos)?;
        for (kind, data, relocs) in sections.into_iter().chain(checksums) {
            if kind == SYMBOLS {
                continue;
            }
            if kind == FRAME_DATA {
                if let Self::Measure { data: plan, .. } = self {
                    plan.read_frames(data, strings, relocs)?;
                }
                continue;
            }
            let segment = if kind == LINES {
                // File blocks use offsets in the checksum table. Its layout
                // is unchanged, so the blocks can be copied verbatim.
                let value = self.segment(data, 4, relocs)?;
                if matches!(value, 0 | 0xffff) {
                    continue;
                }
                Some((4, value))
            } else {
                None
            };
            let len = data.len().next_multiple_of(4);
            let end = pos.checked_add(8 + len).ok_or("module stream too large")?;
            match self {
                Self::Measure { data: plan, root, .. } => {
                    if kind == FILE_CHECKSUMS {
                        plan.checksums(data, strings, *root, pos + 8)?;
                    }
                }
                Self::Write { out, .. } => {
                    let buf = &mut out[pos..end];
                    write_ul32(buf, kind);
                    write_ul32(&mut buf[4..], data.len() as u32);
                    let (body, padding) = buf[8..].split_at_mut(data.len());
                    body.copy_from_slice(data);
                    relocs.write(body, segment);
                    padding.fill(0);
                    if kind == INLINEE_LINES {
                        remap_inlinees(body, types)?;
                    }
                }
            }
            pos = end;
        }
        let c13_bytes = offset(pos)? - sym_bytes;
        if let Self::Write { out, .. } = self {
            // Length of the global references substream.
            write_ul32(&mut out[pos..], 0);
        }
        Ok((sym_bytes, c13_bytes))
    }
}

fn remap_inlinees(data: &mut [u8], types: &TypeMap) -> Result<()> {
    // Each record gives the inlinee ID, file checksum offset and line
    // number. Signature 1 adds a counted array of extra file offsets.
    // The offsets stay valid because we preserve the checksum layout.
    let signature = read_ul32(data.get(..4).ok_or("short inlinee header")?);
    if signature > 1 {
        return Err("unknown inlinee signature");
    }
    let mut records = &mut data[4..];
    while !records.is_empty() {
        let (rec, rest) = records.split_at_mut_checked(12).ok_or("short inlinee record")?;
        write_ul32(rec, types.id(read_ul32(rec)));
        records = rest;
        if signature == 1 {
            let count = read_ul32(records.get(..4).ok_or("short file list")?) as usize;
            if count > (records.len() - 4) / 4 {
                return Err("short file list");
            }
            records = &mut records[4 + count * 4..];
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::WriteBytes;
    use super::super::names::Names;
    use super::*;

    fn sections(input: &[Vec<u8>]) -> Vec<DebugSection<'_>> {
        let id = SectionId::new(crate::input_files::FileId(0), 0);
        input.iter().map(|s| DebugSection::new(id, s, &[])).collect()
    }

    fn plan<'a>(
        input: &'a [Vec<u8>],
        module: u16,
        types: &TypeMap,
        root: Option<&Path>,
    ) -> Result<ModuleData<'a>> {
        super::plan(&sections(input), module, types, root, &|_, _, _| unreachable!())
    }

    fn emit(plan: &ModuleData, input: &[Vec<u8>]) -> Result<Vec<u8>> {
        let mut stream = vec![0xcc; plan.size()];
        plan.write(&sections(input), &TypeMap::default(), &mut stream, &|_, _, _| unreachable!())?;
        Ok(stream)
    }

    fn section(kind: u32, bytes: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.u32(C13);
        buf.u32(kind);
        buf.u32(bytes.len() as u32);
        buf.extend_from_slice(bytes);
        buf.align4();
        buf
    }

    #[test]
    fn frame_offsets_share_one_relocation() {
        use crate::coff::{FileRecord, U32};

        let mut body = vec![0; 4];
        for off in [0, 3] {
            let frame =
                FrameData { rva: U32::new(off), frame_func: U32::new(1), ..Default::default() };
            body.extend_from_slice(frame.as_bytes());
        }
        let data = section(FRAME_DATA, &body);
        let strings = section(STRING_TABLE, b"\0$T0 .raSearch =\0");
        let id = SectionId::new(crate::input_files::FileId(0), 0);
        let relocs = [Reloc { offset: U32::new(12), ..Default::default() }];
        let input = [
            DebugSection::new(id, &data, &relocs),
            DebugSection::new(id, &data, &[]), // discarded function
            DebugSection::new(id, &strings, &[]),
        ];
        let plan = super::plan(&input, 1, &TypeMap::default(), None, &|_, _, dst| {
            write_ul32(dst, 0x1000);
        })
        .unwrap();
        assert_eq!(plan.frames.len(), 2);
        assert_eq!(plan.frames[0].0.rva.get(), 0x1000);
        assert_eq!(plan.frames[1].0.rva.get(), 0x1003);
        assert_eq!(plan.frames[1].1, b"$T0 .raSearch =");
        assert_eq!(plan.c13_bytes, 0);
    }

    #[test]
    fn scope_offsets_include_the_signature_and_record_padding() {
        let mut syms = Vec::new();
        syms.u16(39);
        syms.u16(S_GPROC32_ID);
        syms.resize(36, 0);
        syms.u16(1); // segment
        syms.push(0); // flags
        syms.cstring(b"f");
        syms.u16(14);
        syms.u16(S_INLINESITE);
        syms.extend_from_slice(&[0; 12]);
        syms.u16(2);
        syms.u16(S_INLINESITE_END);
        syms.u16(2);
        syms.u16(S_PROC_ID_END);

        let live = section(SYMBOLS, &syms);
        write_ul16(&mut syms[36..], 0);
        let input = [section(SYMBOLS, &syms), live];
        let data = plan(&input, 3, &TypeMap::default(), None).unwrap();
        let stream = emit(&data, &input).unwrap();
        assert_eq!(data.sym_bytes, 72);
        assert_eq!(read_ul16(&stream[4..]), 42);
        assert_eq!(read_ul16(&stream[6..]), S_GPROC32);
        assert_eq!(read_ul32(&stream[12..]), 68);
        assert_eq!(read_ul32(&stream[52..]), 4);
        assert_eq!(read_ul32(&stream[56..]), 64);
        assert_eq!(read_ul16(&stream[70..]), S_END);
        assert_eq!(data.globals().len(), 1);
        let (name, global) = data.globals().next().unwrap();
        let mut record = vec![0; global.size(name)];
        global.write(name, &mut record);
        assert_eq!(name, b"f");
        assert_eq!(read_ul16(&record[2..]), S_PROCREF);
        assert_eq!(read_ul32(&record[8..]), 4);
        assert_eq!(read_ul16(&record[12..]), 3);
    }

    #[test]
    fn global_records_and_module_offsets() {
        let mut syms = Vec::new();
        for (kind, name) in [(S_GDATA32, b"g"), (S_LDATA32, b"l")] {
            syms.u16(14);
            syms.u16(kind);
            syms.u32(0x74); // int
            syms.u32(0x30);
            syms.u16(2);
            syms.cstring(name);
        }
        syms.u16(14);
        syms.u16(S_CONSTANT);
        syms.u32(0x74);
        syms.u16(0x8003); // LF_LONG
        syms.u32(100000);
        syms.cstring(b"k");
        syms.u16(39);
        syms.u16(S_LPROC32);
        syms.extend_from_slice(&[0; 32]);
        syms.u16(1);
        syms.push(0);
        syms.cstring(b"f");
        syms.u16(2);
        syms.u16(S_END);

        let input = [section(SYMBOLS, &syms)];
        let data = plan(&input, 7, &TypeMap::default(), None).unwrap();
        let stream = emit(&data, &input).unwrap();
        // File-scope static data must appear in both streams. Global data
        // and constants move to the GSI and leave no gap in the module.
        assert_eq!(&stream[4..20], &syms[16..32]);
        assert_eq!(read_ul16(&stream[22..]), S_LPROC32);

        // Place two copies of this module after a public symbol. Only
        // the first S_CONSTANT survives. Both procedures need their own
        // S_LPROCREF, even with an empty module between them.
        use super::super::{Public, gsi};
        let public = Public { name: b"p", section: 1, offset: 4, function: false };
        let (_, publics) = gsi::publics(vec![public]).unwrap();
        let other = plan(&input, 9, &TypeMap::default(), None).unwrap();
        let mut modules = [data, ModuleData::default(), other];
        let (index, plan) = gsi::globals(&mut modules, publics).unwrap();
        let mut hash = vec![0; index.size()];
        index.write(&mut hash);
        let mut records = vec![0; plan.size()];
        plan.write(&modules, &mut records);
        assert_eq!(records.len(), 128);
        assert_eq!(&records[16..64], &syms[..48]);
        assert_eq!(&records[80..112], &syms[..32]);
        for (pos, module) in [(64, 7), (112, 9)] {
            let record = &records[pos..pos + 16];
            assert_eq!(read_ul16(&record[2..]), S_LPROCREF);
            assert_eq!(read_ul32(&record[8..]), 20);
            assert_eq!(read_ul16(&record[12..]), module);
            assert_eq!(&record[14..], b"f\0");
        }
        assert_eq!(read_ul32(&hash[8..]), 7 * 8);
        let mut offsets =
            hash[16..72].as_chunks::<8>().0.iter().map(|r| read_ul32(r)).collect::<Vec<_>>();
        offsets.sort_unstable();
        assert_eq!(offsets, [17, 33, 49, 65, 81, 97, 113]);
    }

    #[test]
    fn duplicate_udts_across_batches() {
        // A typedef may name different types in different objects. Keep
        // the first record for each type, even across module batches.
        let mut syms = Vec::new();
        for ty in [0x74, 0x75, 0x74] {
            syms.u16(10);
            syms.u16(S_UDT);
            syms.u32(ty);
            syms.cstring(b"foo");
        }
        let input = [section(SYMBOLS, &syms.repeat(128))];
        let mut modules: Vec<_> =
            (1..=64).map(|i| plan(&input, i, &TypeMap::default(), None).unwrap()).collect();

        use super::super::gsi;
        let (_, publics) = gsi::publics(Vec::new()).unwrap();
        let (_, records) = gsi::globals(&mut modules, publics).unwrap();
        assert_eq!(modules[0].globals().len(), 2);
        assert!(modules[1..].iter().all(|m| m.globals.is_empty()));
        let mut buf = vec![0; records.size()];
        records.write(&modules, &mut buf);
        assert_eq!(buf, syms[..24]);
    }

    #[test]
    fn file_static_and_checksum_refer_to_the_global_string_table() {
        let mut syms = Vec::new();
        syms.u16(14);
        syms.u16(S_FILESTATIC);
        syms.u32(0x74);
        syms.u32(6); // src.c
        syms.u16(0);
        syms.cstring(b"v");
        let input = [
            section(SYMBOLS, &syms),
            section(FILE_CHECKSUMS, &[6, 0, 0, 0, 0, 0, 0, 0]),
            section(STRING_TABLE, b"\0skip\0src.c\0"),
        ];
        let root = Some(Path::new(r"Z:\src"));
        // The relative path occurs first in S_FILESTATIC and only
        // later as a checksum. The two tables have opposite orders.
        let mut data =
            [root, None, root].map(|dir| plan(&input, 1, &TypeMap::default(), dir).unwrap());
        let mut names = Names::new();
        let files = names.file_info(&mut data);
        assert_eq!(read_ul16(&files[2..]), 2);
        let path = |i| string(&files[28..], read_ul32(&files[i..]) as usize).unwrap();
        assert_eq!(read_ul32(&files[16..]), 0);
        assert_eq!(path(16), br"Z:\src\src.c");
        assert_eq!(path(20), b"src.c");
        assert_eq!(read_ul32(&files[24..]), 0);
        let strings = names.finish();
        let names = &strings[12..];
        let stream = emit(&data[0], &input).unwrap();
        let lookup = |i| string(names, read_ul32(&stream[i..]) as usize).unwrap();
        assert_eq!(lookup(12), b"src.c");
        assert_eq!(lookup(28), br"Z:\src\src.c");
    }

    #[test]
    fn file_offsets_across_batches() {
        // The same names have different local IDs in adjacent batches.
        // Each module starts with a non-file reference to the other name.
        let mut modules = [b"ab", b"ab", b"ba", b"ba"].map(|pair| {
            let mut m = ModuleData::default();
            m.strings.push(0, &pair[..1], None).unwrap();
            for i in 0..50000 {
                m.strings.push(4 + 4 * i, &pair[1..], None).unwrap();
            }
            m.num_files = 50000;
            m
        });
        let mut names = Names::new();
        let files = names.file_info(&mut modules);
        assert_eq!(&names.finish()[12..17], b"\0a\0b\0");
        assert_eq!(&files[20 + 4 * 200000..], b"b\0a\0");
        for (i, m) in modules.iter().enumerate() {
            let offset = if i < 2 { 0 } else { 2 };
            assert_eq!(read_ul32(&files[20 + 4 * 50000 * i..]), offset);
            assert_eq!(m.strings.fixups[0].1, 1 + offset);
            assert!(m.strings.fixups[1..].iter().all(|f| f.1 == 3 - offset));
        }
    }

    #[test]
    fn line_records_use_offsets_within_the_module_checksum_table() {
        let mut lines = Vec::new();
        lines.u32(0x134);
        lines.u16(2);
        lines.u16(0);
        lines.u32(0x20);
        lines.u32(8); // second checksum
        lines.u32(1); // one line
        lines.u32(20);
        lines.u32(0);
        lines.u32(123);
        let input = [
            section(LINES, &lines),
            section(FILE_CHECKSUMS, &[1, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]),
            section(STRING_TABLE, b"\0/x.rs\0/y.rs\0"),
        ];
        let mut data = plan(&input, 1, &TypeMap::default(), None).unwrap();
        let stream = emit(&data, &input).unwrap();
        assert_eq!(data.sym_bytes, 4);
        assert_eq!(data.c13_bytes, 64);
        assert_eq!(&stream[12..44], lines);
        assert_eq!(data.num_files, 2);
        let mut names = Names::new();
        names.file_info(std::slice::from_mut(&mut data));
        let strings = names.finish();
        let stream = emit(&data, &input).unwrap();
        let path = |i| string(&strings[12..], read_ul32(&stream[i..]) as usize).unwrap();
        assert_eq!(path(52), b"/x.rs");
        assert_eq!(path(60), b"/y.rs");
    }

    #[test]
    fn reject_truncated_records_and_invalid_string_indices() {
        let types = TypeMap::default();
        for section in [
            section(SYMBOLS, &[9, 0, 0, 0]),
            section(SYMBOLS, &[2, 0, 6, 0]),
            section(FILE_CHECKSUMS, &[1, 0, 0, 0, 0, 0, 0, 0]),
            section(INLINEE_LINES, &[0; 5]),
            section(INLINEE_LINES, &[2, 0, 0, 0]),
        ] {
            let input = [section];
            assert!(plan(&input, 1, &types, None).and_then(|p| emit(&p, &input)).is_err());
        }
    }

    #[test]
    fn global_constant_relocations() {
        use crate::coff::{IMAGE_REL_AMD64_SECTION, U16, U32};
        let mut sym = Vec::new();
        sym.u16(10);
        sym.u16(S_CONSTANT);
        sym.u32(0x74);
        sym.u16(3);
        sym.cstring(b"x");
        let bytes = section(SYMBOLS, &sym);
        let id = SectionId::new(crate::input_files::FileId(0), 0);
        let types = TypeMap::default();
        let relocs = [Reloc {
            offset: U32::new(20),
            ty: U16::new(IMAGE_REL_AMD64_SECTION),
            ..Default::default()
        }];
        let sections = [DebugSection::new(id, &bytes, &relocs)];

        // The only record moves to the GSI, so no module stream will
        // be written. Its value must be final before deduplication.
        let plan = super::plan(&sections, 1, &types, None, &|_, _, dst| {
            write_ul16(dst, read_ul16(dst) + 2)
        })
        .unwrap();
        assert_eq!(read_ul16(&plan.global_records[8..]), 5);
        assert_eq!(plan.globals().next().unwrap().0, b"x");
    }

    #[test]
    fn relocations_follow_kept_records_only_once() {
        use crate::coff::{IMAGE_REL_AMD64_SECREL, IMAGE_REL_AMD64_SECTION, U16, U32};
        let mut syms = Vec::new();
        for (kind, addend) in [(S_GDATA32, 0), (S_LDATA32, 1), (S_LTHREAD32, 0xfffe)] {
            syms.u16(14);
            syms.u16(kind);
            syms.u32(0x74);
            syms.u32(4);
            syms.u16(addend);
            syms.cstring(b"x");
        }
        let mut bytes = section(SYMBOLS, &syms);
        bytes.extend_from_slice(&section(LINES, &[0; 12])[4..]);

        // The line record follows the three data records. Reverse the
        // relocation table to exercise producers that don't sort it.
        let relocs = [72, 68, 56, 52, 40, 36, 24, 20].map(|pos| {
            let ty = if pos % 8 == 0 { IMAGE_REL_AMD64_SECTION } else { IMAGE_REL_AMD64_SECREL };
            Reloc { offset: U32::new(pos), ty: U16::new(ty), ..Default::default() }
        });
        let id = SectionId::new(crate::input_files::FileId(0), 0);
        let input = [DebugSection::new(id, &bytes, &relocs)];
        let calls = std::sync::Mutex::new(Vec::new());
        let relocate = |_, rel: &Reloc, dst: &mut [u8]| {
            calls.lock().unwrap().push(rel.offset.get());
            if rel.ty.get() == IMAGE_REL_AMD64_SECTION {
                write_ul16(dst, read_ul16(dst) + 1);
            } else {
                write_ul32(dst, read_ul32(dst) + 8);
            }
        };
        let types = TypeMap::default();
        let plan = super::plan(&input, 1, &types, None, &relocate).unwrap();
        let mut out = vec![0; plan.size()];
        plan.write(&input, &types, &mut out, &relocate).unwrap();

        // The third segment becomes 0xffff, so its SECREL is unused.
        // The second record appears in both streams but is relocated once.
        let mut calls = calls.into_inner().unwrap();
        calls.sort_unstable();
        assert_eq!(calls, [20, 24, 36, 40, 56, 68, 72]);
        assert_eq!(&out[4..20], &plan.global_records[16..32]);
        assert_eq!(read_ul32(&out[12..]), 12);
        assert_eq!(read_ul16(&out[16..]), 2);
        assert_eq!(read_ul32(&out[28..]), 8);
        assert_eq!(read_ul16(&out[32..]), 1);
    }
}
