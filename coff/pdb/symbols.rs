//! An object can have many .debug$S sections, e.g. one per COMDAT. Each
//! contains a sequence of tagged subsections. A PDB module stream instead
//! starts with all the symbol records, followed by the C13 subsections
//! (line numbers, inlinees and file checksums) and a global reference list.
//!
//! Each object has its own type and string indices. When we reach this
//! point the PDB type tables are complete, so we can translate the types
//! in parallel. We collect references to strings and patch them later,
//! once we can assign offsets in /names in input order.

use std::path::Path;

use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};

use super::names::Names;
use super::types::{TypeMap, numeric_size};
use super::{WriteBytes, append_path};

const C13: u32 = 4;
const SYMBOLS: u32 = 0xf1;
const LINES: u32 = 0xf2;
const STRING_TABLE: u32 = 0xf3;
const FILE_CHECKSUMS: u32 = 0xf4;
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

#[derive(Default)]
pub(super) struct ModuleData {
    pub stream: Vec<u8>,
    pub sym_bytes: u32,
    pub c13_bytes: u32,
    global_records: Vec<u8>,
    globals: Vec<Global>,
    strings: StringFixups,
    num_files: usize,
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

    fn iter(&self) -> impl ExactSizeIterator<Item = (u32, &[u8])> {
        self.fixups.iter().enumerate().map(|(i, &(pos, end))| {
            let start = if i == 0 { 0 } else { self.fixups[i - 1].1 };
            (pos, &self.bytes[start as usize..end as usize])
        })
    }
}

// A procedure name is already in the module's symbol stream. Keep its
// offset until we can write S_PROCREF directly into the shared symbol
// stream. Other globals can be removed from the module, so keep a copy.
enum Global {
    Procedure { offset: u32, module: u16, name_len: u16 },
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
    let end = memchr::memchr(0, bytes).ok_or("unterminated string")?;
    Ok(&bytes[..end])
}

fn offset(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| "module stream too large")
}

// Record offsets below include the CodeView length and kind, four bytes in
// all. Object records need not be aligned. A PDB includes padding in the
// length of each symbol, so all references must use the new offsets.
fn append_symbol(buf: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let len = u16::try_from(data.len().next_multiple_of(4) - 2)
        .map_err(|_| "symbol too long after alignment")?;
    buf.u16(len);
    buf.extend_from_slice(&data[2..]);
    buf.align4();
    Ok(())
}

// A procedure in the object may refer to a function ID. In a PDB a
// procedure refers to the type that the ID record names. Inline sites
// and the various call lists keep their ID references in the IPI stream.
fn remap_types(kind: u16, buf: &mut [u8], types: &TypeMap) -> Result<u16> {
    let (pos, is_id) = match kind {
        S_GPROC32_ID | S_LPROC32_ID => {
            let kind = if kind == S_GPROC32_ID { S_GPROC32 } else { S_LPROC32 };
            write_ul16(&mut buf[2..], kind);
            let field = buf.get_mut(28..32).ok_or("short procedure")?;
            write_ul32(field, types.function_type(read_ul32(field)));
            return Ok(kind);
        }
        S_PROC_ID_END => {
            write_ul16(&mut buf[2..], S_END);
            return Ok(S_END);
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
            return Ok(kind);
        }
        _ => return Ok(kind),
    };
    let field = buf.get_mut(pos..pos + 4).ok_or("short symbol record")?;
    let index = read_ul32(field);
    write_ul32(field, if is_id { types.id(index) } else { types.ty(index) });
    Ok(kind)
}

// A discarded contribution has a null segment. Its non-COMDAT debug
// records may still be present in a shared .debug$S, e.g. for static data.
fn discarded(kind: u16, data: &[u8]) -> Result<bool> {
    let pos = match kind {
        S_LPROC32 | S_GPROC32 | S_LPROC32_ID | S_GPROC32_ID => 36,
        S_LDATA32 | S_GDATA32 | S_LTHREAD32 | S_GTHREAD32 => 12,
        S_BLOCK32 | S_THUNK32 => 20,
        S_SEPCODE => 28,
        S_LABEL32 | S_CALLSITEINFO | S_HEAPALLOCSITE => 8,
        _ => return Ok(false),
    };
    let segment = read_ul16(data.get(pos..pos + 2).ok_or("missing symbol address")?);
    Ok(matches!(segment, 0 | 0xffff))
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

impl ModuleData {
    pub fn fix_strings<'a>(&'a mut self, names: &mut Names<'a>) {
        for (pos, name) in self.strings.iter() {
            write_ul32(&mut self.stream[pos as usize..], names.insert(name));
        }
    }

    pub fn globals(&self) -> impl ExactSizeIterator<Item = (&[u8], GlobalRecord<'_>)> {
        self.globals.iter().map(|g| match *g {
            Global::Procedure { offset, module, name_len } => {
                let data = &self.stream[offset as usize..];
                let kind = if read_ul16(&data[2..]) == S_GPROC32 { S_PROCREF } else { S_LPROCREF };
                (
                    &data[39..39 + name_len as usize],
                    GlobalRecord::Procedure { kind, module, offset },
                )
            }
            Global::Record { offset, name_offset, name_len } => {
                let data = &self.global_records[offset as usize..];
                let start = name_offset as usize;
                let end = 2 + read_ul16(data) as usize;
                (&data[start..start + name_len as usize], GlobalRecord::Bytes(&data[..end]))
            }
        })
    }

    pub fn files(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        // The checksum subsection comes last, so its filename references
        // occupy the tail of the string fixups in DBI file order.
        let first = self.strings.fixups.len() - self.num_files;
        self.strings.iter().skip(first).map(|(_, name)| name)
    }

    fn symbols(
        &mut self,
        mut data: &[u8],
        module: u16,
        types: &TypeMap,
        strings: &[u8],
        scopes: &mut Vec<usize>,
    ) -> Result<()> {
        while !data.is_empty() {
            if data.len() < 4 {
                return Err("short symbol header");
            }
            let size = read_ul16(data) as usize + 2;
            if size < 4 || size > data.len() {
                return Err("invalid symbol length");
            }
            let (sym, rest) = data.split_at(size);
            data = rest;
            let kind = read_ul16(&sym[2..]);
            let start = self.stream.len();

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
                write_ul32(&mut self.stream[open + 8..], offset(start)?);
            } else if scopes.last() == Some(&0) || discarded(kind, sym)? {
                if opening {
                    scopes.push(0);
                }
                continue;
            }

            append_symbol(&mut self.stream, sym)?;
            let buf = &mut self.stream[start..start + size];
            let kind = remap_types(kind, buf, types)?;
            if opening {
                if buf.len() < 12 {
                    return Err("short scope record");
                }
                write_ul32(&mut buf[4..], offset(scopes.last().copied().unwrap_or(0))?);
                scopes.push(start);
            }

            // The global index stores actual data and type records. For a
            // procedure it holds just a reference into this module stream.
            let name_pos = match kind {
                S_GPROC32 | S_LPROC32 => {
                    let name = string(sym, 39)?;
                    self.globals.push(Global::Procedure {
                        offset: offset(start)?,
                        module,
                        name_len: name.len() as u16,
                    });
                    continue;
                }
                S_FILESTATIC => {
                    // ModuleFilename names the defining compilation unit.
                    // Keep its spelling even when /pdbsourcepath redirects
                    // the paths used to find source files.
                    let index = read_ul32(sym.get(8..12).ok_or("short file static")?);
                    let name = string(strings, index as usize)?;
                    self.strings.push(start + 8, name, None)?;
                    continue;
                }
                S_GDATA32 | S_GTHREAD32 | S_PROCREF | S_LPROCREF => 14,
                S_LDATA32 | S_LTHREAD32 if scopes.is_empty() => 14,
                S_UDT if scopes.is_empty() => 8,
                S_CONSTANT if scopes.is_empty() => {
                    8 + numeric_size(&sym[8..]).ok_or("invalid constant")?
                }
                _ => continue,
            };
            let name = string(sym, name_pos)?;
            self.globals.push(Global::Record {
                offset: offset(self.global_records.len())?,
                name_offset: name_pos as u16,
                name_len: name.len() as u16,
            });
            self.global_records.extend_from_slice(&self.stream[start..]);
            if !matches!(kind, S_LDATA32 | S_LTHREAD32) {
                self.stream.truncate(start);
            }
        }
        if !scopes.is_empty() {
            return Err("unterminated symbol scope");
        }
        Ok(())
    }

    // The line and inlinee records refer to file checksums by offset.
    // Preserve the layout of the table and only replace its string indices.
    fn checksums(
        &mut self,
        mut data: &[u8],
        strings: &[u8],
        source_path: Option<&Path>,
    ) -> Result<()> {
        self.stream.u32(FILE_CHECKSUMS);
        self.stream.u32(offset(data.len())?);
        while !data.is_empty() {
            if data.len() < 6 {
                return Err("short checksum header");
            }
            let name = string(strings, read_ul32(data) as usize)?;
            self.strings.push(self.stream.len(), name, source_path)?;
            self.num_files += 1;
            let size = (6 + data[4] as usize).next_multiple_of(4);
            let (entry, rest) = data.split_at_checked(size).ok_or("short checksum")?;
            self.stream.extend_from_slice(entry);
            data = rest;
        }
        Ok(())
    }

    fn lines(&mut self, data: &[u8]) -> Result<()> {
        if data.len() < 12 {
            return Err("short lines header");
        }
        if matches!(read_ul16(&data[4..]), 0 | 0xffff) {
            return Ok(());
        }
        // Every file block includes a 12-byte header, one eight-byte
        // entry per line and, optionally, one column pair per line.
        let stride = if read_ul16(&data[6..]) & 1 == 0 { 8 } else { 12 };
        let mut blocks = &data[12..];
        while !blocks.is_empty() {
            if blocks.len() < 12 {
                return Err("short line block");
            }
            let count = read_ul32(&blocks[4..]) as usize;
            let size = read_ul32(&blocks[8..]) as usize;
            if size < 12 || size > blocks.len() || count > (size - 12) / stride {
                return Err("invalid line block size");
            }
            blocks = &blocks[size..];
        }
        self.stream.u32(LINES);
        self.stream.u32(offset(data.len())?);
        self.stream.extend_from_slice(data);
        self.stream.align4();
        Ok(())
    }

    fn inlinees(&mut self, data: &[u8], types: &TypeMap) -> Result<()> {
        // Each record gives the inlinee ID, file checksum offset and line
        // number. Signature 1 adds a counted array of extra file offsets.
        // The offsets stay valid because we preserve the checksum layout.
        let signature = read_ul32(data.get(..4).ok_or("short inlinee header")?);
        if signature > 1 {
            return Err("unknown inlinee signature");
        }
        self.stream.u32(INLINEE_LINES);
        self.stream.u32(offset(data.len())?);
        let start = self.stream.len();
        self.stream.extend_from_slice(data);
        let mut records = &mut self.stream[start + 4..];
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
}

pub(super) fn merge(
    symbols: &[Vec<u8>],
    module_index: u16,
    types: &TypeMap,
    source_path: Option<&Path>,
) -> Result<ModuleData> {
    // An object's .debug$S sections share a string table and a checksum
    // table. Either may occur after the COMDAT sections that need them.
    let mut sections = Vec::new();
    let mut strings = &[][..];
    let mut checksums = None;
    for section in symbols {
        if section.is_empty() {
            continue;
        }
        let (magic, mut data) = section.split_at_checked(4).ok_or("short CodeView signature")?;
        if read_ul32(magic) != C13 {
            continue;
        }
        while !data.is_empty() {
            let (header, rest) = data.split_at_checked(8).ok_or("short subsection header")?;
            let kind = read_ul32(header);
            let size = read_ul32(&header[4..]) as usize;
            let body = rest.get(..size).ok_or("subsection extends past end of section")?;
            data = rest.get(size.next_multiple_of(4)..).unwrap_or_default();
            match kind {
                STRING_TABLE => strings = body,
                FILE_CHECKSUMS => checksums = Some(body),
                SYMBOLS | LINES | INLINEE_LINES => sections.push((kind, body)),
                _ => (),
            }
        }
    }

    let mut result = ModuleData::default();
    // Most of the input string table consists of absolute source paths
    // that we will use verbatim in the checksum fixups.
    if checksums.is_some() {
        result.strings.bytes.reserve_exact(strings.len());
    }
    result.stream.u32(C13);
    let mut scopes = Vec::new();
    let mut c13_size = checksums.map_or(0, |data| 8 + data.len());
    for &(kind, data) in &sections {
        if kind == SYMBOLS {
            result.symbols(data, module_index, types, strings, &mut scopes)?;
        } else {
            c13_size += 8 + data.len().next_multiple_of(4);
        }
    }
    result.sym_bytes = offset(result.stream.len())?;

    // Line tables can be larger than the symbols. Their input size gives
    // us an upper bound, so no module needs to double its allocation as
    // we append the C13 subsections and the final four-byte length.
    result.stream.reserve_exact(c13_size + 4);
    for &(kind, data) in &sections {
        match kind {
            LINES => result.lines(data)?,
            INLINEE_LINES => result.inlinees(data, types)?,
            _ => (),
        }
    }
    if let Some(data) = checksums {
        result.checksums(data, strings, source_path)?;
    }
    result.c13_bytes = offset(result.stream.len())? - result.sym_bytes;
    result.stream.u32(0); // Length of the global references substream.
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let data = merge(&input, 3, &TypeMap::default(), None).unwrap();
        assert_eq!(data.sym_bytes, 72);
        assert_eq!(read_ul16(&data.stream[4..]), 42);
        assert_eq!(read_ul16(&data.stream[6..]), S_GPROC32);
        assert_eq!(read_ul32(&data.stream[12..]), 68);
        assert_eq!(read_ul32(&data.stream[52..]), 4);
        assert_eq!(read_ul32(&data.stream[56..]), 64);
        assert_eq!(read_ul16(&data.stream[70..]), S_END);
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
        let data = merge(&input, 7, &TypeMap::default(), None).unwrap();
        // File-scope static data must appear in both streams. Global data
        // and constants move to the GSI and leave no gap in the module.
        assert_eq!(&data.stream[4..20], &syms[16..32]);
        assert_eq!(read_ul16(&data.stream[22..]), S_LPROC32);

        // Place two copies of this module after a public symbol. Only
        // the first S_CONSTANT survives. Both procedures need their own
        // S_LPROCREF, even with an empty module between them.
        use super::super::{Public, gsi};
        let public = Public { name: b"p", section: 1, offset: 4, function: false };
        let (_, publics) = gsi::publics(vec![public]).unwrap();
        let other = merge(&input, 9, &TypeMap::default(), None).unwrap();
        let modules = [data, ModuleData::default(), other];
        let (index, plan) = gsi::globals(&modules, publics).unwrap();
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
    fn file_static_and_checksum_refer_to_the_global_string_table() {
        use super::super::{MODULES, NAMES, names};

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
        let data = merge(&input, 1, &TypeMap::default(), root).unwrap();
        assert_eq!(data.files().collect::<Vec<_>>(), [br"Z:\src\src.c"]);

        let mut streams = vec![Vec::new(); MODULES as usize];
        let mut modules = [data];
        names::add_streams(&mut streams, &mut modules, &[]).unwrap();
        let names = &streams[NAMES as usize][12..];
        let stream = &modules[0].stream;
        let lookup = |i| string(names, read_ul32(&stream[i..]) as usize).unwrap();
        assert_eq!(lookup(12), b"src.c");
        assert_eq!(lookup(28), br"Z:\src\src.c");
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
        let data = merge(&input, 1, &TypeMap::default(), None).unwrap();
        assert_eq!(data.sym_bytes, 4);
        assert_eq!(data.c13_bytes, 64);
        assert_eq!(&data.stream[12..44], lines);
        assert_eq!(data.files().collect::<Vec<_>>(), [b"/x.rs", b"/y.rs"]);
        assert_eq!(data.strings.iter().collect::<Vec<_>>(), [(52, &b"/x.rs"[..]), (60, b"/y.rs")]);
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
            section(LINES, &[0; 11]),
            section(LINES, &[0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]),
        ] {
            assert!(merge(&[section], 1, &types, None).is_err());
        }
    }
}
