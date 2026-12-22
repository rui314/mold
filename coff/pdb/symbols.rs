//! An object can have many .debug$S sections, e.g. one per COMDAT. Each
//! contains a sequence of tagged subsections. A PDB module stream instead
//! starts with all the symbol records, followed by the C13 subsections
//! (line numbers, inlinees and file checksums) and a global reference list.
//!
//! Walk the records twice. First measure each module and collect its
//! globals and file names. Once the MSF layout and /names offsets are
//! known, write the local records directly to the module stream. Both
//! passes use the same rules for dropping records and adjusting offsets.

use std::path::Path;

use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};

use super::append_path;
use super::names::Names;
use super::types::{TypeMap, numeric_size};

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
    // Only the synthetic linker module has no input to read at write time.
    pub linker: Vec<u8>,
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

// For a procedure the GSI needs its name and final offset, not a copy of
// the entire symbol. Other globals can disappear from the module, so
// keep their complete remapped records. Both share one buffer.
enum Global {
    Procedure { offset: u32, module: u16, kind: u16, name_offset: u32, name_len: u16 },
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
fn write_symbol(kind: u16, sym: &[u8], out: &mut [u8], types: &TypeMap) -> Result<()> {
    out[..sym.len()].copy_from_slice(sym);
    if out.len() != sym.len() {
        write_ul16(out, (out.len() - 2) as u16);
        out[sym.len()..].fill(0);
    }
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
        // DBI has consumed files(). Reuse each end offset for the final
        // /names offset, to be patched when the module is written.
        let mut start = 0;
        for (_, end) in &mut self.strings.fixups {
            let name = &self.strings.bytes[start..*end as usize];
            start = *end as usize;
            *end = names.insert(name);
        }
    }

    pub fn globals(&self) -> impl ExactSizeIterator<Item = (&[u8], GlobalRecord<'_>)> {
        self.globals.iter().map(|g| match *g {
            Global::Procedure { offset, module, kind, name_offset, name_len } => {
                let start = name_offset as usize;
                let name = &self.global_records[start..start + name_len as usize];
                (name, GlobalRecord::Procedure { kind, module, offset })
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

    pub fn size(&self) -> usize {
        self.sym_bytes as usize + self.c13_bytes as usize + 4
    }

    pub fn write(&self, symbols: &[Vec<u8>], types: &TypeMap, out: &mut [u8]) -> Result<()> {
        if out.len() != self.size() {
            return Err("incorrect module stream size");
        }
        let sizes = Pass::Write(out).walk(symbols, types)?;
        if sizes != (self.sym_bytes, self.c13_bytes) {
            return Err("module size changed during link");
        }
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

pub(super) fn plan(
    symbols: &[Vec<u8>],
    module: u16,
    types: &TypeMap,
    root: Option<&Path>,
) -> Result<ModuleData> {
    let mut data = ModuleData::default();
    let mut pass = Pass::Measure { data: &mut data, module, root };
    (data.sym_bytes, data.c13_bytes) = pass.walk(symbols, types)?;
    Ok(data)
}

enum Pass<'a> {
    Measure { data: &'a mut ModuleData, module: u16, root: Option<&'a Path> },
    Write(&'a mut [u8]),
}

impl Pass<'_> {
    fn symbols(
        &mut self,
        mut data: &[u8],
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
            if size < 4 || size > data.len() {
                return Err("invalid symbol length");
            }
            let (sym, rest) = data.split_at(size);
            data = rest;
            let kind = read_ul16(&sym[2..]);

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
                if let Self::Write(out) = self {
                    write_ul32(&mut out[open + 8..], offset(pos)?);
                }
            } else if scopes.last() == Some(&0) || discarded(kind, sym)? {
                if opening {
                    scopes.push(0);
                }
                continue;
            }

            let len = size.next_multiple_of(4);
            if len - 2 > u16::MAX as usize {
                return Err("symbol too long after alignment");
            }
            if opening && size < 12 {
                return Err("short scope record");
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
                    let name_pos = match kind {
                        S_UDT => 8,
                        S_CONSTANT => {
                            8 + numeric_size(sym.get(8..).ok_or("short symbol record")?)
                                .ok_or("invalid constant")?
                        }
                        _ => 14,
                    };
                    let name = string(sym, name_pos)?;
                    let start = data.global_records.len();
                    data.globals.push(Global::Record {
                        offset: offset(start)?,
                        name_offset: name_pos as u16,
                        name_len: name.len() as u16,
                    });
                    data.global_records.resize(start + len, 0);
                    write_symbol(kind, sym, &mut data.global_records[start..], types)?;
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
                            name_offset: offset(data.global_records.len())?,
                            name_len: name.len() as u16,
                        });
                        data.global_records.extend_from_slice(name);
                    }
                    S_FILESTATIC => {
                        // ModuleFilename retains its spelling even when
                        // /pdbsourcepath redirects source file paths.
                        let index = read_ul32(sym.get(8..12).ok_or("short file static")?);
                        data.strings.push(pos + 8, string(strings, index as usize)?, None)?;
                    }
                    _ => (),
                },
                Self::Write(out) => {
                    let buf = out.get_mut(pos..end).ok_or("module size changed during link")?;
                    write_symbol(kind, sym, buf, types)?;
                    if opening {
                        write_ul32(&mut buf[4..], offset(scopes.last().copied().unwrap_or(0))?);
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

    fn walk(&mut self, symbols: &[Vec<u8>], types: &TypeMap) -> Result<(u32, u32)> {
        // A module's string and checksum tables can appear after the
        // COMDAT sections that use them. Emit the checksums last so their
        // names occupy the tail of the fixups in DBI file order.
        let mut sections = Vec::new();
        let mut strings = &[][..];
        let mut checksums = None;
        for section in symbols {
            if section.is_empty() {
                continue;
            }
            let (magic, mut data) =
                section.split_at_checked(4).ok_or("short CodeView signature")?;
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
                    FILE_CHECKSUMS => checksums = Some((kind, body)),
                    SYMBOLS | LINES | INLINEE_LINES => sections.push((kind, body)),
                    _ => (),
                }
            }
        }

        if let Self::Measure { data, .. } = self
            && checksums.is_some()
        {
            data.strings.bytes.reserve_exact(strings.len());
        }
        if let Self::Write(out) = self {
            write_ul32(out, C13);
        }
        let mut pos = 4;
        let mut scopes = Vec::new();
        for &(kind, data) in &sections {
            if kind == SYMBOLS {
                pos = self.symbols(data, types, strings, &mut scopes, pos)?;
            }
        }
        let sym_bytes = offset(pos)?;
        for (kind, data) in sections.into_iter().chain(checksums) {
            if kind == SYMBOLS {
                continue;
            }
            if kind == LINES {
                if data.len() < 12 {
                    return Err("short lines header");
                }
                if matches!(read_ul16(&data[4..]), 0 | 0xffff) {
                    continue;
                }
            }
            let len = data.len().next_multiple_of(4);
            let end = pos.checked_add(8 + len).ok_or("module stream too large")?;
            match self {
                Self::Measure { data: plan, root, .. } => {
                    if kind == FILE_CHECKSUMS {
                        plan.checksums(data, strings, *root, pos + 8)?;
                    }
                }
                Self::Write(out) => {
                    let buf = out.get_mut(pos..end).ok_or("module size changed during link")?;
                    write_ul32(buf, kind);
                    write_ul32(&mut buf[4..], offset(data.len())?);
                    buf[8..8 + data.len()].copy_from_slice(data);
                    buf[8 + data.len()..].fill(0);
                    match kind {
                        LINES => check_lines(data)?,
                        INLINEE_LINES => remap_inlinees(&mut buf[8..8 + data.len()], types)?,
                        _ => (),
                    }
                }
            }
            pos = end;
        }
        let c13_bytes = offset(pos)? - sym_bytes;
        if let Self::Write(out) = self {
            // Length of the global references substream.
            write_ul32(out.get_mut(pos..pos + 4).ok_or("module size changed during link")?, 0);
        }
        Ok((sym_bytes, c13_bytes))
    }
}

fn check_lines(data: &[u8]) -> Result<()> {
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
    Ok(())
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
    use super::*;

    fn emit(plan: &ModuleData, input: &[Vec<u8>]) -> Result<Vec<u8>> {
        let mut stream = vec![0xcc; plan.size()];
        plan.write(input, &TypeMap::default(), &mut stream)?;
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
        let data = plan(&input, 1, &TypeMap::default(), root).unwrap();
        assert_eq!(data.files().collect::<Vec<_>>(), [br"Z:\src\src.c"]);

        let mut streams = vec![Vec::new(); MODULES as usize];
        let mut modules = [data];
        names::add_streams(&mut streams, &mut modules, &[]).unwrap();
        let names = &streams[NAMES as usize][12..];
        let stream = emit(&modules[0], &input).unwrap();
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
        let data = plan(&input, 1, &TypeMap::default(), None).unwrap();
        let stream = emit(&data, &input).unwrap();
        assert_eq!(data.sym_bytes, 4);
        assert_eq!(data.c13_bytes, 64);
        assert_eq!(&stream[12..44], lines);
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
            let input = [section];
            assert!(plan(&input, 1, &types, None).and_then(|p| emit(&p, &input)).is_err());
        }
    }
}
