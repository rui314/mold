//! PE/COFF records in their file representation.
//!
//! The tables in an archive member can start at any alignment. All the
//! records have alignment one, so that even the largest tables can be
//! viewed directly in the input, on hosts of either byte order.

use mold_common::bytes::{cstr_at, display, split_once};
pub use mold_common::endian::le::{U16, U32, U64};
use mold_common::endian::{read_il32, read_ul16, read_ul32};
pub use mold_common::record::{FileRecord, record_from_bytes, records_from_bytes};

pub use crate::coff_consts::*;

/// BigObj and short import objects both start with these four bytes.
/// BigObj additionally identifies itself with a GUID at offset 12.
const ANON_OBJECT: &[u8] = b"\x00\x00\xff\xff";
const BIGOBJ: &[u8] = b"\xc7\xa1\xba\xd1\xee\xba\xa9\x4b\xaf\x20\xfa\xf6\x6a\xa4\xdc\xb8";
const CL_GL: &[u8] = b"\x38\xfe\xb3\x0c\xa5\xd9\xab\x4d\xac\x9b\xd6\xb6\x22\x26\x53\xc2";
const RESOURCE: &[u8] = b"\0\0\0\0\x20\0\0\0\xff\xff\0\0\xff\xff\0\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Object,
    Import,
    Archive,
    ThinArchive,
    Bitcode,
    Resource,
    Unknown,
}

/// Classify each archive member independently. Import libraries can
/// contain both ordinary COFF objects and short import records.
pub fn get_file_type(data: &[u8]) -> FileType {
    if data.starts_with(b"!<arch>\n") {
        return FileType::Archive;
    }
    if data.starts_with(b"!<thin>\n") {
        return FileType::ThinArchive;
    }
    if data.starts_with(b"BC\xc0\xde") || data.starts_with(b"\xde\xc0\x17\x0b") {
        return FileType::Bitcode;
    }
    if data.starts_with(RESOURCE) {
        return FileType::Resource;
    }
    if data.starts_with(ANON_OBJECT) {
        return match data.get(12..28) {
            Some(CL_GL) => FileType::Object,
            Some(BIGOBJ) if read_ul16(&data[4..]) >= 2 => FileType::Object,
            _ if data.get(4..6) == Some(&[0, 0]) => FileType::Import,
            _ => FileType::Unknown,
        };
    }
    // Recognize other common machine types for a target mismatch diagnostic.
    if data.len() < 4 {
        return FileType::Unknown;
    }
    match read_ul16(data) {
        IMAGE_FILE_MACHINE_AMD64
        | IMAGE_FILE_MACHINE_I386
        | IMAGE_FILE_MACHINE_ARMNT
        | IMAGE_FILE_MACHINE_ARM64
        | IMAGE_FILE_MACHINE_ARM64EC
        | IMAGE_FILE_MACHINE_ARM64X
        | IMAGE_FILE_MACHINE_UNKNOWN => FileType::Object,
        _ => FileType::Unknown,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileHeader {
    pub machine: U16,
    pub num_sections: U16,
    pub timestamp: U32,
    pub symbol_offset: U32,
    pub num_symbols: U32,
    pub optional_header_size: U16,
    pub characteristics: U16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct OptionalHeader<Word, BaseOfData> {
    pub magic: U16,
    pub linker_version: [u8; 2],
    pub code_size: U32,
    pub initialized_size: U32,
    pub uninitialized_size: U32,
    pub entry: U32,
    pub code_base: U32,
    // PE32+ omits BaseOfData and widens ImageBase to 64 bits.
    pub data_base: BaseOfData,
    pub image_base: Word,
    pub section_align: U32,
    pub file_align: U32,
    pub os_version: [U16; 2],
    pub image_version: [U16; 2],
    pub subsystem_version: [U16; 2],
    pub win32_version: U32,
    pub image_size: U32,
    pub headers_size: U32,
    pub checksum: U32,
    pub subsystem: U16,
    pub dll_characteristics: U16,
    pub stack_reserve: Word,
    pub stack_commit: Word,
    pub heap_reserve: Word,
    pub heap_commit: Word,
    pub loader_flags: U32,
    pub num_directories: U32,
    pub directories: [[U32; 2]; 16],
}

pub type OptionalHeader32 = OptionalHeader<U32, U32>;
pub type OptionalHeader64 = OptionalHeader<U64, ()>;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ExportDirectory {
    pub characteristics: U32,
    pub timestamp: U32,
    pub version: [U16; 2],
    pub name: U32,
    pub base: U32,
    pub num_addresses: U32,
    pub num_names: U32,
    // RVAs of the three tables. The ordinal table maps name indices
    // to zero-based slots in the address table.
    pub addresses: U32,
    pub names: U32,
    pub ordinals: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ImportDescriptor {
    pub lookup: U32,
    pub timestamp: U32,
    pub forwarder_chain: U32,
    pub name: U32,
    pub iat: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DelayImportDescriptor {
    pub attributes: U32,
    pub name: U32,
    pub module_handle: U32,
    pub iat: U32,
    pub lookup: U32,
    pub bound_iat: U32,
    pub unload_iat: U32,
    pub timestamp: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceDirectory {
    pub characteristics: U32,
    pub timestamp: U32,
    pub version: [U16; 2],
    pub num_names: U16,
    pub num_ids: U16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceDirectoryEntry {
    // The high bit distinguishes a string from an ID in name, and
    // a subdirectory from a data entry in offset.
    pub name: U32,
    pub offset: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceDataEntry {
    pub rva: U32,
    pub size: U32,
    pub codepage: U32,
    pub reserved: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DebugDirectory {
    pub characteristics: U32,
    pub timestamp: U32,
    pub version: [U16; 2],
    pub ty: U32,
    pub size: U32,
    pub rva: U32,
    pub file_offset: U32,
}

// x86 frame pointer omission records in .debug$F and DEBUG_S_FRAMEDATA.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FpoData {
    pub rva: U32,
    pub code_size: U32,
    pub locals: U32,
    pub params: U16,
    pub attributes: U16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameData {
    pub rva: U32,
    pub code_size: U32,
    pub local_size: U32,
    pub params_size: U32,
    pub max_stack: U32,
    pub frame_func: U32,
    pub prolog_size: U16,
    pub saved_regs_size: U16,
    pub flags: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BigObjHeader {
    pub sig1: U16,
    pub sig2: U16,
    pub version: U16,
    pub machine: U16,
    pub timestamp: U32,
    pub class_id: [u8; 16],
    pub unused: [U32; 4],
    pub num_sections: U32,
    pub symbol_offset: U32,
    pub num_symbols: U32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SectionHeader {
    pub name: [u8; 8],
    pub virtual_size: U32,
    pub virtual_address: U32,
    pub size: U32,
    pub data_offset: U32,
    pub reloc_offset: U32,
    pub line_offset: U32,
    pub num_relocs: U16,
    pub num_lines: U16,
    pub characteristics: U32,
}

impl SectionHeader {
    pub fn has_extended_reloc_count(&self) -> bool {
        self.num_relocs.get() == u16::MAX
            && self.characteristics.get() & IMAGE_SCN_LNK_NRELOC_OVFL != 0
    }

    pub fn alignment(&self) -> u32 {
        let flags = self.characteristics.get();
        if flags & IMAGE_SCN_TYPE_NO_PAD != 0 {
            return 1;
        }
        let shift = (flags & IMAGE_SCN_ALIGN_MASK) >> 20;
        if shift == 0 { 16 } else { 1 << (shift - 1) }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Reloc {
    pub offset: U32,
    pub symbol: U32,
    pub ty: U16,
}

/// BigObj widens the section number from 16 to 32 bits.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SymbolRecord<T> {
    pub name: [u8; 8],
    pub value: U32,
    pub section_number: T,
    pub ty: U16,
    pub storage_class: u8,
    pub num_aux: u8,
}

pub type Symbol16 = SymbolRecord<U16>;
pub type Symbol32 = SymbolRecord<U32>;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ImportHeader {
    pub sig1: U16,
    pub sig2: U16,
    pub version: U16,
    pub machine: U16,
    pub timestamp: U32,
    pub size: U32,
    pub hint: U16,
    pub type_info: U16,
}

macro_rules! file_record {
    ($record:ty, $size:literal) => {
        const _: () = assert!(size_of::<$record>() == $size && align_of::<$record>() == 1);
        // SAFETY: these repr(C) records consist of bytes and byte-backed
        // integers with alignment one, and contain no padding.
        unsafe impl FileRecord for $record {}
    };
}

file_record!(FileHeader, 20);
file_record!(OptionalHeader32, 224);
file_record!(OptionalHeader64, 240);
file_record!(ExportDirectory, 40);
file_record!(ImportDescriptor, 20);
file_record!(DelayImportDescriptor, 32);
file_record!(ResourceDirectory, 16);
file_record!(ResourceDirectoryEntry, 8);
file_record!(ResourceDataEntry, 16);
file_record!(DebugDirectory, 28);
file_record!(FpoData, 16);
file_record!(FrameData, 32);
file_record!(BigObjHeader, 56);
file_record!(SectionHeader, 40);
file_record!(Reloc, 10);
file_record!(Symbol16, 18);
file_record!(Symbol32, 20);
file_record!(ImportHeader, 20);

/// A short import record describes a single import by name or by ordinal.
/// `name` is its public COFF name. `import_name` is the name in the DLL's
/// export table, empty for imports by ordinal.
#[derive(Clone, Copy, Debug)]
pub struct ImportObject<'a> {
    pub machine: u16,
    pub name: &'a [u8],
    pub dll: &'a [u8],
    pub import_name: &'a [u8],
    pub ty: u16,
    pub name_type: u16,
    pub hint: u16,
}

/// The symbols defined by an import library use the DLL's basename
/// without its last extension.
pub fn dll_stem(name: &[u8]) -> &[u8] {
    &name[..memchr::memrchr(b'.', name).unwrap_or(name.len())]
}

impl<'a> ImportObject<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, String> {
        let (hdr, strings) = header::<ImportHeader>(data).ok_or("truncated import header")?;
        if hdr.size.get() as usize != strings.len() {
            return Err("invalid size of short import record".into());
        }

        let (name, rest) = split_once(strings, 0).ok_or("unterminated import name")?;
        let (dll, rest) = split_once(rest, 0).ok_or("unterminated DLL name")?;
        if name.is_empty() || dll.is_empty() {
            return Err("empty import or DLL name".into());
        }

        let ty = hdr.type_info.get() & 3;
        if ty > IMPORT_CONST {
            return Err(format!("invalid import type {ty}"));
        }
        let name_type = (hdr.type_info.get() >> 2) & 7;
        let import_name = match name_type {
            IMPORT_ORDINAL => &[][..],
            IMPORT_NAME => name,
            IMPORT_NAME_NOPREFIX | IMPORT_NAME_UNDECORATE => {
                let s = match name {
                    [b'?' | b'@' | b'_', rest @ ..] => rest,
                    _ => name,
                };
                if name_type == IMPORT_NAME_UNDECORATE {
                    s.split(|&b| b == b'@').next().unwrap()
                } else {
                    s
                }
            }
            IMPORT_NAME_EXPORTAS => split_once(rest, 0).ok_or("missing export name")?.0,
            _ => return Err(format!("invalid import name type {name_type}")),
        };
        // An empty name tells the IAT writer to use the hint as an ordinal.
        if import_name.is_empty() && name_type != IMPORT_ORDINAL {
            return Err("empty export name".into());
        }
        Ok(Self {
            machine: hdr.machine.get(),
            name,
            dll,
            import_name,
            ty,
            name_type,
            hint: hdr.hint.get(),
        })
    }
}

/// An ordinary or BigObj object. Large tables remain in the mapped file,
/// including for archive members that are ultimately not selected.
#[derive(Clone, Copy, Debug)]
pub struct CoffObject<'a> {
    pub machine: u16,
    pub timestamp: u32,
    pub sections: &'a [SectionHeader],
    pub symbols: CoffSymbols<'a>,
    data: &'a [u8],
}

impl<'a> CoffObject<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, String> {
        let obj = Self::parse_headers(data)?;
        obj.symbols.check_aux_records()?;
        Ok(obj)
    }

    // Check auxiliary records while the linker walks the symbol table
    // to avoid scanning it twice.
    pub(crate) fn parse_headers(data: &'a [u8]) -> Result<Self, String> {
        let big = data.starts_with(ANON_OBJECT);
        let (machine, timestamp, off, nsec, symoff, nsyms) = if big {
            if data.get(12..28) == Some(CL_GL) {
                return Err("MSVC /GL object is not native COFF. Recompile without /GL".into());
            }
            let (hdr, _) = header::<BigObjHeader>(data).ok_or("truncated BigObj header")?;
            (
                hdr.machine.get(),
                hdr.timestamp.get(),
                size_of::<BigObjHeader>(),
                hdr.num_sections.get(),
                hdr.symbol_offset.get(),
                hdr.num_symbols.get(),
            )
        } else {
            let (hdr, _) = header::<FileHeader>(data).ok_or("truncated COFF header")?;
            (
                hdr.machine.get(),
                hdr.timestamp.get(),
                size_of::<FileHeader>() + hdr.optional_header_size.get() as usize,
                u32::from(hdr.num_sections.get()),
                hdr.symbol_offset.get(),
                hdr.num_symbols.get(),
            )
        };

        let sections = table::<SectionHeader>(data, off, nsec, "section header")?;
        let symbols = CoffSymbols::parse(data, symoff, nsyms, big)?;
        Ok(Self { machine, timestamp, sections, symbols, data })
    }

    pub fn section_name(&self, sec: &'a SectionHeader) -> Result<&'a [u8], String> {
        let name = cstr_at(&sec.name, 0);
        let Some(digits) = name.strip_prefix(b"/") else {
            return Ok(name);
        };

        // Long section names have a decimal offset in the string table.
        // LLVM uses six base64 digits for offsets too large for seven
        // decimal digits.
        let offset = if let Some(digits) = digits.strip_prefix(b"/") {
            base64_offset(digits)
        } else {
            std::str::from_utf8(digits).ok().and_then(|s| s.parse().ok())
        };
        let offset = offset.ok_or_else(|| format!("invalid section name '{}'", display(name)))?;
        string_at(self.symbols.strings, offset)
    }

    /// BSS has a size, but no bytes in the file.
    pub fn section_data(&self, sec: &SectionHeader) -> Result<&'a [u8], String> {
        let off = sec.data_offset.get() as usize;
        let size = sec.size.get() as usize;
        if size == 0
            || off == 0 && sec.characteristics.get() & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0
        {
            return Ok(&[]);
        }
        if off == 0 {
            return Err("missing COFF section data".into());
        }
        self.data
            .get(off..off.saturating_add(size))
            .ok_or_else(|| format!("section data out of bounds (offset {off:#x}, size {size:#x})"))
    }

    pub fn relocations(&self, sec: &SectionHeader) -> Result<&'a [Reloc], String> {
        let off = sec.reloc_offset.get() as usize;
        let n = sec.num_relocs.get();
        if n == 0 {
            return Ok(&[]);
        }
        if off == 0 {
            return Err("missing COFF relocation table".into());
        }
        if sec.has_extended_reloc_count() {
            // The count in the first record includes that record itself.
            let count = table::<Reloc>(self.data, off, 1, "relocation")?[0].offset.get();
            return table(self.data, off, count, "relocation")?
                .get(1..)
                .ok_or_else(|| "missing relocation count".into());
        }
        table(self.data, off, n.into(), "relocation")
    }
}

pub(crate) fn header<T: FileRecord>(data: &[u8]) -> Option<(&T, &[u8])> {
    let (bytes, rest) = data.split_at_checked(size_of::<T>())?;
    Some((record_from_bytes(bytes), rest))
}

pub(crate) fn table<'a, T: FileRecord>(
    data: &'a [u8],
    off: usize,
    n: u32,
    what: &str,
) -> Result<&'a [T], String> {
    let size = (n as usize).checked_mul(size_of::<T>());
    let Some(bytes) = data.get(off..).and_then(|s| s.get(..size?)) else {
        return Err(format!("{what} table out of bounds (offset {off:#x}, count {n})"));
    };
    Ok(records_from_bytes(bytes))
}

fn base64_offset(digits: &[u8]) -> Option<u32> {
    let mut off = 0u64;
    for &c in digits {
        let d = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        off = off * 64 + u64::from(d);
    }
    u32::try_from(off).ok()
}

#[inline]
fn string_at(strings: &[u8], offset: u32) -> Result<&[u8], String> {
    if offset < 4 || strings.len() <= offset as usize {
        return Err(format!("invalid COFF string table offset {offset:#x}"));
    }
    Ok(cstr_at(strings, offset as usize))
}

/// Section definition auxiliary symbol.
#[derive(Clone, Copy, Debug)]
pub struct SectionDef {
    pub length: u32,
    pub checksum: u32,
    pub number: u32,
    pub selection: u8,
}

/// Weak external auxiliary symbol. The tag is the COFF symbol index of
/// the fallback definition.
#[derive(Clone, Copy, Debug)]
pub struct WeakExternal {
    pub tag_index: u32,
    pub characteristics: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct CoffSymbols<'a> {
    bytes: &'a [u8],
    strings: &'a [u8],
    stride: usize,
}

impl<'a> CoffSymbols<'a> {
    fn parse(data: &'a [u8], off: u32, n: u32, big: bool) -> Result<Self, String> {
        let stride = if big { size_of::<Symbol32>() } else { size_of::<Symbol16>() };
        if off == 0 {
            if n != 0 {
                return Err("missing COFF symbol table".into());
            }
            return Ok(Self { bytes: &[], strings: &[], stride });
        }
        let size = (n as usize).checked_mul(stride);
        let Some((bytes, rest)) = data.get(off as usize..).and_then(|s| s.split_at_checked(size?))
        else {
            return Err(format!("symbol table out of bounds (offset {off:#x}, count {n})"));
        };

        // The size includes the size field itself. cvtres also writes
        // zero for an empty table.
        let size = read_ul32(rest.get(..4).ok_or("missing COFF string table")?) as usize;
        let strings = rest.get(..size).ok_or("truncated COFF string table")?;

        Ok(Self { bytes, strings, stride })
    }

    pub(crate) fn check_aux_records(&self) -> Result<(), String> {
        self.iter().try_for_each(|(i, sym)| sym.check_aux(i))
    }

    /// The number of entries including auxiliary symbols, for arrays
    /// indexed by a COFF relocation's symbol number.
    pub fn len(&self) -> usize {
        self.bytes.len() / self.stride
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Look up a symbol by its raw index. The caller must already know
    /// that the index denotes a primary symbol, not an auxiliary record.
    pub fn get(&self, index: usize) -> Option<CoffSymbol<'a>> {
        let bytes = self.bytes.get(index.checked_mul(self.stride)?..)?;
        if bytes.is_empty() {
            return None;
        }
        Some(CoffSymbol { bytes, strings: self.strings, stride: self.stride })
    }

    /// Visits primary symbols in order, retaining their raw indices.
    pub fn iter(&self) -> impl Iterator<Item = (usize, CoffSymbol<'a>)> {
        let mut i = 0;
        std::iter::from_fn(move || {
            let index = i;
            let sym = self.get(i)?;
            i += 1 + sym.num_aux() as usize;
            Some((index, sym))
        })
    }
}

/// View of a symbol and the records following it. Only the section
/// number changes width in BigObj, so index the fields after it from
/// the end of the record.
#[derive(Clone, Copy, Debug)]
pub struct CoffSymbol<'a> {
    bytes: &'a [u8],
    strings: &'a [u8],
    stride: usize,
}

impl<'a> CoffSymbol<'a> {
    pub fn name(&self) -> Result<&'a [u8], String> {
        if read_ul32(self.bytes) == 0 {
            string_at(self.strings, read_ul32(&self.bytes[4..]))
        } else {
            Ok(cstr_at(&self.bytes[..8], 0))
        }
    }

    pub fn value(&self) -> u32 {
        read_ul32(&self.bytes[8..])
    }

    pub fn section_number(&self) -> i32 {
        if self.stride == size_of::<Symbol32>() {
            return read_il32(&self.bytes[12..]);
        }
        // Only 0xff00..=0xffff are reserved. In particular ordinary
        // objects can have more than 32767 sections.
        let n = read_ul16(&self.bytes[12..]);
        if n >= 0xff00 { i32::from(n as i16) } else { i32::from(n) }
    }

    pub fn ty(&self) -> u16 {
        read_ul16(&self.bytes[self.stride - 4..])
    }

    pub fn storage_class(&self) -> u8 {
        self.bytes[self.stride - 2]
    }

    pub fn num_aux(&self) -> u8 {
        self.bytes[self.stride - 1]
    }

    #[inline]
    pub(crate) fn check_aux(&self, index: usize) -> Result<(), String> {
        if (1 + self.num_aux() as usize) * self.stride > self.bytes.len() {
            return Err(format!("truncated auxiliary record for COFF symbol {index}"));
        }
        Ok(())
    }

    /// The auxiliary records occupy whole symbol slots, including the
    /// extra two bytes of padding per record in BigObj.
    pub fn aux_data(&self) -> Option<&'a [u8]> {
        let n = self.num_aux() as usize;
        if n == 0 {
            return None;
        }
        self.bytes.get(self.stride..(n + 1) * self.stride)
    }

    pub fn section_def(&self) -> Option<SectionDef> {
        if self.storage_class() != IMAGE_SYM_CLASS_STATIC {
            return None;
        }
        let aux = self.aux_data()?;
        let mut number = u32::from(read_ul16(&aux[12..]));
        if self.stride == size_of::<Symbol32>() {
            number |= u32::from(read_ul16(&aux[16..])) << 16;
        }
        Some(SectionDef {
            length: read_ul32(aux),
            checksum: read_ul32(&aux[8..]),
            number,
            selection: aux[14],
        })
    }

    pub fn weak_external(&self) -> Option<WeakExternal> {
        if self.storage_class() != IMAGE_SYM_CLASS_WEAK_EXTERNAL {
            return None;
        }
        let aux = self.aux_data()?;
        Some(WeakExternal { tag_index: read_ul32(aux), characteristics: read_ul32(&aux[4..]) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import(ty: u16, name_type: u16, strings: &[u8]) -> Vec<u8> {
        let hdr = ImportHeader {
            sig2: U16::new(0xffff),
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            hint: U16::new(42),
            size: U32::new(strings.len() as u32),
            type_info: U16::new(ty | name_type << 2),
            ..Default::default()
        };
        [hdr.as_bytes(), strings].concat()
    }

    #[test]
    fn file_types() {
        assert_eq!(get_file_type(b"!<arch>\n"), FileType::Archive);
        assert_eq!(get_file_type(b"!<thin>\n"), FileType::ThinArchive);
        assert_eq!(get_file_type(b"BC\xc0\xde"), FileType::Bitcode);
        assert_eq!(get_file_type(b"\xde\xc0\x17\x0b"), FileType::Bitcode);
        assert_eq!(get_file_type(RESOURCE), FileType::Resource);
        assert_eq!(get_file_type(b"\0\0\x01\0"), FileType::Object);
        assert_eq!(get_file_type(b"\x64\x86\x02\0"), FileType::Object);
        assert_eq!(get_file_type(b""), FileType::Unknown);
        let gl = [ANON_OBJECT, &[0; 8], CL_GL].concat();
        assert_eq!(get_file_type(&gl), FileType::Object);
        assert!(CoffObject::parse(&gl).unwrap_err().contains("/GL"));
    }

    #[test]
    fn import_names() {
        for (ty, name_type, expected) in [
            (IMPORT_CODE, IMPORT_ORDINAL, ""),
            (IMPORT_DATA, IMPORT_NAME, "_f@4"),
            (IMPORT_CONST, IMPORT_NAME_NOPREFIX, "f@4"),
            (IMPORT_CODE, IMPORT_NAME_UNDECORATE, "f"),
            (IMPORT_CODE, IMPORT_NAME_EXPORTAS, "other"),
        ] {
            let mut strings = b"_f@4\0lib.dll\0".to_vec();
            if name_type == IMPORT_NAME_EXPORTAS {
                strings.extend_from_slice(b"other\0");
            }
            let bytes = import(ty, name_type, &strings);
            assert_eq!(get_file_type(&bytes), FileType::Import);
            let record = ImportObject::parse(&bytes).unwrap();
            assert_eq!(record.name, b"_f@4");
            assert_eq!(record.dll, b"lib.dll");
            assert_eq!(record.import_name, expected.as_bytes());
            assert_eq!(record.hint, 42);
            assert_eq!(record.ty, ty);
        }
    }

    #[test]
    fn invalid_imports() {
        let bytes = import(IMPORT_CODE, IMPORT_NAME, b"f\0lib.dll\0");
        for end in 0..bytes.len() {
            assert!(ImportObject::parse(&bytes[..end]).is_err());
        }
        assert!(ImportObject::parse(&import(IMPORT_CODE, IMPORT_NAME, b"f\0lib")).is_err());
        assert!(
            ImportObject::parse(&import(IMPORT_CODE, IMPORT_NAME_EXPORTAS, b"f\0lib\0")).is_err()
        );
        assert!(ImportObject::parse(&import(IMPORT_CODE, 7, b"f\0lib\0")).is_err());
    }

    #[test]
    fn unaligned_tables_and_long_names() {
        let hdr = FileHeader {
            num_sections: U16::new(2),
            symbol_offset: U32::new(103),
            num_symbols: U32::new(1),
            ..Default::default()
        };
        let a = SectionHeader {
            name: *b"/4\0\0\0\0\0\0",
            size: U32::new(3),
            data_offset: U32::new(100),
            ..Default::default()
        };
        let b = SectionHeader {
            name: *b"//AAAAAE",
            size: U32::new(1024),
            characteristics: U32::new(IMAGE_SCN_CNT_UNINITIALIZED_DATA | IMAGE_SCN_ALIGN_4BYTES),
            ..Default::default()
        };
        let sym = Symbol16 { name: *b"\0\0\0\0\x04\0\0\0", ..Default::default() };
        let bytes = [
            &[0][..],
            hdr.as_bytes(),
            a.as_bytes(),
            b.as_bytes(),
            b"abc",
            sym.as_bytes(),
            b"\x12\0\0\0.llvm_addrsig\0",
        ]
        .concat();
        let obj = CoffObject::parse(&bytes[1..]).unwrap();
        for sec in obj.sections {
            assert_eq!(obj.section_name(sec).unwrap(), b".llvm_addrsig");
        }
        assert_eq!(obj.symbols.get(0).unwrap().name().unwrap(), b".llvm_addrsig");
        assert_eq!(obj.section_data(&obj.sections[0]).unwrap(), b"abc");
        assert_eq!(obj.sections[0].alignment(), 16);
        assert!(obj.section_data(&obj.sections[1]).unwrap().is_empty());
        assert_eq!(obj.sections[1].alignment(), 4);
        for end in 1..bytes.len() {
            assert!(CoffObject::parse(&bytes[1..end]).is_err());
        }
    }

    #[test]
    fn symbols_skip_auxiliary_records() {
        let weak = Symbol16 {
            name: *b"weak\0\0\0\0",
            storage_class: IMAGE_SYM_CLASS_WEAK_EXTERNAL,
            num_aux: 1,
            ..Default::default()
        };
        let mut aux = [0; 18];
        aux[0] = 2;
        aux[4] = IMAGE_WEAK_EXTERN_SEARCH_ALIAS as u8;
        let target = Symbol16 {
            name: *b"fallback",
            section_number: U16::new(0xffff),
            value: U32::new(123),
            storage_class: IMAGE_SYM_CLASS_EXTERNAL,
            ..Default::default()
        };
        let bytes = [&[0][..], weak.as_bytes(), &aux, target.as_bytes(), &[0; 4]].concat();
        let syms = CoffSymbols::parse(&bytes, 1, 3, false).unwrap();
        assert_eq!(syms.len(), 3);
        assert_eq!(syms.iter().map(|(i, _)| i).collect::<Vec<_>>(), [0, 2]);
        let w = syms.get(0).unwrap().weak_external().unwrap();
        assert_eq!(w.characteristics, IMAGE_WEAK_EXTERN_SEARCH_ALIAS);
        let def = syms.get(w.tag_index as usize).unwrap();
        assert_eq!(def.name().unwrap(), b"fallback");
        assert_eq!(def.section_number(), IMAGE_SYM_ABSOLUTE);
        assert_eq!(def.value(), 123);
        assert!(syms.get(usize::MAX).is_none());
        let hdr = FileHeader {
            symbol_offset: U32::new(size_of::<FileHeader>() as u32),
            num_symbols: U32::new(1),
            ..Default::default()
        };
        let truncated = [hdr.as_bytes(), weak.as_bytes(), &[0; 4]].concat();
        assert!(CoffObject::parse(&truncated).unwrap_err().contains("truncated auxiliary"));
    }

    #[test]
    fn bigobj_section_numbers() {
        let hdr = BigObjHeader {
            sig2: U16::new(0xffff),
            version: U16::new(2),
            class_id: BIGOBJ.try_into().unwrap(),
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            symbol_offset: U32::new(56),
            num_symbols: U32::new(2),
            ..Default::default()
        };
        let sym = Symbol32 {
            name: *b".debug$S",
            section_number: U32::new(0x10009),
            storage_class: IMAGE_SYM_CLASS_STATIC,
            num_aux: 1,
            ..Default::default()
        };
        let mut aux = [0; 20];
        aux[12] = 8;
        aux[14] = IMAGE_COMDAT_SELECT_ASSOCIATIVE;
        aux[16] = 1;
        let bytes = [hdr.as_bytes(), sym.as_bytes(), &aux, &[4, 0, 0, 0]].concat();
        assert_eq!(get_file_type(&bytes), FileType::Object);
        let obj = CoffObject::parse(&bytes).unwrap();
        let s = obj.symbols.get(0).unwrap();
        assert_eq!(s.section_number(), 0x10009);
        let def = s.section_def().unwrap();
        assert_eq!(def.selection, IMAGE_COMDAT_SELECT_ASSOCIATIVE);
        assert_eq!(def.number, 0x10008);
    }

    #[test]
    fn extended_relocations() {
        let n = 0x1_0000;
        let hdr = FileHeader { num_sections: U16::new(1), ..Default::default() };
        let sec = SectionHeader {
            characteristics: U32::new(IMAGE_SCN_LNK_NRELOC_OVFL),
            reloc_offset: U32::new(60),
            num_relocs: U16::new(u16::MAX),
            ..Default::default()
        };
        let marker = Reloc { offset: U32::new(n + 1), ..Default::default() };
        let mut bytes = [hdr.as_bytes(), sec.as_bytes(), marker.as_bytes()].concat();
        bytes.resize(bytes.len() + n as usize * size_of::<Reloc>(), 0);
        let obj = CoffObject::parse(&bytes).unwrap();
        let rels = obj.relocations(&obj.sections[0]).unwrap();
        assert_eq!(rels.len(), n as usize);
        assert_eq!(rels[0].offset.get(), 0);
        bytes.pop();
        let obj = CoffObject::parse(&bytes).unwrap();
        assert!(obj.relocations(&obj.sections[0]).is_err());
    }
}
