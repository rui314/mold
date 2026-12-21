//! The export directory of a PE image and the import library for its users.
//! Both are made from the same set of exports. NONAME suppresses an entry in
//! the image's name table, while PRIVATE suppresses the import library member.

use std::io::Write;
use std::path::Path;

use mold_common::bytes::write_cstr;
use mold_common::endian::{write_ul16, write_ul32};
use mold_common::output_file::OutputFile;
use rayon::prelude::*;

use crate::cmdline::Export;
use crate::coff::*;

const DIRECTORY_SIZE: usize = 40;

pub struct Exports {
    dll: Vec<u8>,
    timestamp: u32,
    entries: Vec<Export>,
    base: u16,
    num_addresses: usize,
    num_names: usize,
    size: u32,
}

impl Exports {
    pub fn new(dll_name: &[u8], exports: &[Export], timestamp: u32) -> Result<Self, String> {
        let dll = dll_name.rsplit(|c| matches!(c, b'/' | b'\\')).next().unwrap().to_vec();
        if dll.is_empty() || dll.contains(&0) {
            return Err("invalid DLL name".into());
        }

        // The loader binary-searches the name table. Keep the sort stable
        // so an explicit /export or .def entry wins over a later .drectve
        // for the same name (e.g. one from __declspec(dllexport)).
        let mut entries: Vec<_> = exports.par_iter().with_min_len(256).cloned().collect();
        entries.par_sort_by(|a, b| a.name.cmp(&b.name));
        entries.dedup_by(|a, b| a.name == b.name);

        // Reserve the user-specified ordinals. As in lld-link, assign the
        // remaining ones in name order starting above the highest reserved
        // ordinal. Gaps in the ordinal range have a zero address.
        let mut used = hashbrown::HashSet::new();
        let mut max = 0;
        for e in &entries {
            if e.name.is_empty()
                || e.name.contains('\0')
                || e.import_symbol.as_ref().is_some_and(|s| s.is_empty() || s.contains('\0'))
                || e.forward_to.as_ref().is_some_and(|s| s.is_empty() || s.contains('\0'))
            {
                return Err(format!("invalid export: {}", e.name));
            }
            if let Some(ord) = e.ordinal {
                if ord == 0 {
                    return Err(format!("invalid export ordinal 0 for {}", e.name));
                }
                if !used.insert(ord) {
                    return Err(format!("duplicate export ordinal {ord} for {}", e.name));
                }
                max = max.max(ord);
            } else if e.noname {
                return Err(format!("NONAME export needs an ordinal: {}", e.name));
            }
        }

        let mut base = u16::MAX;
        let mut num_names = 0;
        let mut strings = dll.len() + 1;
        for e in &mut entries {
            let ord = if let Some(ord) = e.ordinal {
                ord
            } else {
                max = max.checked_add(1).ok_or("too many exported symbols (max 65535)")?;
                e.ordinal = Some(max);
                max
            };
            base = base.min(ord);
            if !e.noname {
                num_names += 1;
                strings += e.name.len() + 1;
            }
            if let Some(dest) = &e.forward_to {
                strings += dest.len() + 1;
            }
        }

        let num_addresses = if entries.is_empty() { 0 } else { usize::from(max - base) + 1 };
        let size = if entries.is_empty() {
            0
        } else {
            u32::try_from(DIRECTORY_SIZE + 4 * num_addresses + 6 * num_names + strings)
                .map_err(|_| "export table is too large")?
        };
        Ok(Self { dll, timestamp, entries, base, num_addresses, num_names, size })
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    pub fn write(
        &self,
        buf: &mut [u8],
        rva: u32,
        symbol_rva: impl Fn(&[u8]) -> Option<u32>,
    ) -> Result<(), String> {
        if self.entries.is_empty() {
            return Ok(());
        }
        rva.checked_add(self.size).ok_or("export table exceeds the RVA range")?;
        let buf = &mut buf[..self.size as usize];
        let addresses = DIRECTORY_SIZE;
        let names = addresses + self.num_addresses * 4;
        let ordinals = names + self.num_names * 4;
        let mut strings = ordinals + self.num_names * 2;

        // IMAGE_EXPORT_DIRECTORY and its three parallel tables. The ordinal
        // table maps name indices to zero-based slots in the address table.
        buf[..strings].fill(0);
        write_ul32(&mut buf[4..], self.timestamp);
        write_ul32(&mut buf[12..], rva + strings as u32);
        write_ul32(&mut buf[16..], self.base.into());
        write_ul32(&mut buf[20..], self.num_addresses as u32);
        write_ul32(&mut buf[24..], self.num_names as u32);
        write_ul32(&mut buf[28..], rva + addresses as u32);
        // Some PE readers map these RVAs even when the arrays are empty.
        write_ul32(&mut buf[32..], rva + names as u32);
        write_ul32(&mut buf[36..], rva + ordinals as u32);

        strings += write_cstr(&mut buf[strings..], &self.dll);
        let mut name_idx = 0;
        for e in &self.entries {
            let slot = e.ordinal.unwrap() - self.base;
            // An address inside the export directory points to a forwarder
            // string (e.g. KERNEL32.Sleep). All other addresses are RVAs
            // of functions or data in this image.
            let addr = if let Some(dest) = &e.forward_to {
                let addr = rva + strings as u32;
                strings += write_cstr(&mut buf[strings..], dest.as_bytes());
                addr
            } else {
                symbol_rva(e.target.as_bytes()).ok_or_else(|| {
                    format!("undefined symbol: {} (exported as {})", e.target, e.name)
                })?
            };
            write_ul32(&mut buf[addresses + usize::from(slot) * 4..], addr);
            if !e.noname {
                write_ul32(&mut buf[names + name_idx * 4..], rva + strings as u32);
                write_ul16(&mut buf[ordinals + name_idx * 2..], slot);
                strings += write_cstr(&mut buf[strings..], e.name.as_bytes());
                name_idx += 1;
            }
        }
        debug_assert_eq!(strings, buf.len());
        Ok(())
    }

    pub fn write_implib(&self, path: &Path) -> Result<(), String> {
        let (index, data) = self.import_library().finish()?;
        let size = index.len() as u64 + data.len() as u64;
        let mut file = OutputFile::open(path, size, 0o666, false, true);
        let (head, body) = file.buf().split_at_mut(index.len());
        head.copy_from_slice(&index);
        body.copy_from_slice(&data);
        file.close();
        Ok(())
    }

    fn import_library(&self) -> Archive<'_> {
        let mut lib = Archive::new(&self.dll);
        lib.add_descriptors();

        // A named import's hint is its index in the PE name table. PRIVATE
        // exports occupy a slot there even though they have no member here.
        let mut name_idx = 0;
        for e in &self.entries {
            let (name_type, hint) = if e.noname {
                (IMPORT_ORDINAL, e.ordinal.unwrap())
            } else {
                let i = name_idx;
                name_idx += 1;
                (if e.import_symbol.is_some() { IMPORT_NAME_EXPORTAS } else { IMPORT_NAME }, i)
            };
            if e.private {
                continue;
            }

            // EXPORTAS adds the name to look up in the DLL as a third
            // string when it differs from the one seen by the caller.
            let name = e.import_symbol.as_deref().unwrap_or(&e.name).as_bytes();
            let (alias, nul) = if name_type == IMPORT_NAME_EXPORTAS {
                (e.name.as_bytes(), b"\0".as_slice())
            } else {
                (&[][..], &[][..])
            };
            let ty = if e.constant {
                IMPORT_CONST
            } else if e.data {
                IMPORT_DATA
            } else {
                IMPORT_CODE
            };
            let header = ImportHeader {
                sig2: U16::new(0xffff),
                machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
                size: U32::new((name.len() + self.dll.len() + 2 + alias.len() + nul.len()) as u32),
                hint: U16::new(hint),
                type_info: U16::new(name_type << 2 | ty),
                ..Default::default()
            };
            lib.add(&[header.as_bytes(), name, b"\0", &self.dll, b"\0", alias, nul]);
            lib.symbol(b"__imp_", name);
            if ty != IMPORT_DATA {
                lib.symbol(b"", name);
            }
        }
        lib
    }
}

// The import library is a COFF archive. Each member has the DLL's name,
// so one entry in the long-name table suffices for the entire archive.
#[derive(Default)]
struct Archive<'a> {
    dll: &'a [u8],
    name: Vec<u8>,
    data: Vec<u8>,
    offsets: Vec<usize>,
    // Pack the names of all symbols into the first index's string table.
    // sym_members[i] is the member defining the i-th symbol there.
    sym_members: Vec<usize>,
    strings: Vec<u8>,
}

impl<'a> Archive<'a> {
    fn new(dll: &'a [u8]) -> Self {
        let name = if dll.len() >= 16 { b"/0".to_vec() } else { [dll, b"/"].concat() };
        Self { dll, name, ..Default::default() }
    }

    fn symbol(&mut self, prefix: &[u8], name: &[u8]) {
        self.sym_members.push(self.offsets.len() - 1);
        self.strings.extend_from_slice(prefix);
        self.strings.extend_from_slice(name);
        self.strings.push(0);
    }

    fn add(&mut self, parts: &[&[u8]]) {
        self.offsets.push(self.data.len());
        member_header(&mut self.data, &self.name, parts.iter().map(|s| s.len()).sum());
        for part in parts {
            self.data.extend_from_slice(part);
        }
        if !self.data.len().is_multiple_of(2) {
            self.data.push(b'\n');
        }
    }

    // link.exe uses three ordinary COFF objects in addition to the short
    // imports. The first defines the DLL's descriptor, referencing the
    // start of its import lookup table, DLL name, and import address table.
    // It also pulls in the other two objects to terminate these tables.
    fn add_descriptors(&mut self) {
        let stem = &self.dll[..memchr::memrchr(b'.', self.dll).unwrap_or(self.dll.len())];
        let descriptor = [b"__IMPORT_DESCRIPTOR_".as_slice(), stem].concat();
        let null_descriptor = b"__NULL_IMPORT_DESCRIPTOR";
        let null_thunk = [b"\x7f".as_slice(), stem, b"_NULL_THUNK_DATA"].concat();
        let dll = [self.dll, b"\0"].concat();

        let reloc = |offset, symbol| Reloc {
            offset: U32::new(offset),
            symbol: U32::new(symbol),
            ty: U16::new(IMAGE_REL_AMD64_ADDR32NB),
        };
        let relocs = [reloc(0, 3), reloc(12, 2), reloc(16, 4)];
        let object = descriptor_object(
            &[
                (*b".idata$2", IMAGE_SCN_ALIGN_4BYTES, &[0; 20], &relocs),
                (*b".idata$6", IMAGE_SCN_ALIGN_2BYTES, &dll, &[]),
            ],
            &[
                (&descriptor, 1, IMAGE_SYM_CLASS_EXTERNAL),
                (b".idata$2", 1, IMAGE_SYM_CLASS_SECTION),
                (b".idata$6", 2, IMAGE_SYM_CLASS_STATIC),
                (b".idata$4", 0, IMAGE_SYM_CLASS_SECTION),
                (b".idata$5", 0, IMAGE_SYM_CLASS_SECTION),
                (null_descriptor, 0, IMAGE_SYM_CLASS_EXTERNAL),
                (&null_thunk, 0, IMAGE_SYM_CLASS_EXTERNAL),
            ],
        );
        self.add(&[&object]);
        self.symbol(b"", &descriptor);

        let object = descriptor_object(
            &[(*b".idata$3", IMAGE_SCN_ALIGN_4BYTES, &[0; 20], &[])],
            &[(null_descriptor, 1, IMAGE_SYM_CLASS_EXTERNAL)],
        );
        self.add(&[&object]);
        self.symbol(b"", null_descriptor);

        let object = descriptor_object(
            &[
                (*b".idata$5", IMAGE_SCN_ALIGN_8BYTES, &[0; 8], &[]),
                (*b".idata$4", IMAGE_SCN_ALIGN_8BYTES, &[0; 8], &[]),
            ],
            &[(&null_thunk, 1, IMAGE_SYM_CLASS_EXTERNAL)],
        );
        self.add(&[&object]);
        self.symbol(b"", &null_thunk);
    }

    // The first linker member lists archive offsets and symbol names in
    // member order, in big endian. The second uses little-endian indices
    // into an offset array, in lexicographic order for binary search.
    fn finish(self) -> Result<(Vec<u8>, Vec<u8>), String> {
        let n = self.sym_members.len();
        let m = self.offsets.len();
        let strings = self.strings.len();
        let first = (4 + n * 4 + strings).next_multiple_of(2);
        let second = (8 + m * 4 + n * 2 + strings).next_multiple_of(2);
        // At the PE export limit, 16-bit indices can overflow. Retain
        // the first (32-bit) index alone as in a GNU archive in that case.
        let two_indices = m < u16::MAX as usize;
        let terminator: &[u8] = if two_indices { b"\0" } else { b"/\n" };
        let mut size = 8 + 60 + first;
        if two_indices {
            size += 60 + second;
        }
        if self.dll.len() >= 16 {
            size += 60 + (self.dll.len() + terminator.len()).next_multiple_of(2);
        }
        if size as u64 + self.data.len() as u64 > u32::MAX as u64 {
            return Err("import library is too large".into());
        }

        let offset = |i: usize| (size + self.offsets[i]) as u32;
        let mut buf = Vec::with_capacity(size);
        buf.extend_from_slice(b"!<arch>\n");
        member_header(&mut buf, b"/", first);
        buf.extend_from_slice(&(n as u32).to_be_bytes());
        for &i in &self.sym_members {
            buf.extend_from_slice(&offset(i).to_be_bytes());
        }
        buf.extend_from_slice(&self.strings);
        if !buf.len().is_multiple_of(2) {
            buf.push(0);
        }

        if two_indices {
            let mut symbols: Vec<_> =
                self.strings.split(|&c| c == 0).zip(self.sym_members).collect();
            symbols.par_sort_unstable();
            member_header(&mut buf, b"/", second);
            buf.extend_from_slice(&(m as u32).to_le_bytes());
            for i in 0..m {
                buf.extend_from_slice(&offset(i).to_le_bytes());
            }
            buf.extend_from_slice(&(n as u32).to_le_bytes());
            for &(_, i) in &symbols {
                buf.extend_from_slice(&((i + 1) as u16).to_le_bytes());
            }
            for (name, _) in symbols {
                buf.extend_from_slice(name);
                buf.push(0);
            }
            if !buf.len().is_multiple_of(2) {
                buf.push(0);
            }
        }
        if self.dll.len() >= 16 {
            member_header(&mut buf, b"//", self.dll.len() + terminator.len());
            buf.extend_from_slice(self.dll);
            buf.extend_from_slice(terminator);
            if !buf.len().is_multiple_of(2) {
                buf.push(b'\n');
            }
        }
        debug_assert_eq!(buf.len(), size);
        Ok((buf, self.data))
    }
}

fn member_header(buf: &mut Vec<u8>, name: &[u8], size: usize) {
    let start = buf.len();
    buf.resize(start + 60, b' ');
    let header = &mut buf[start..];
    header[..name.len()].copy_from_slice(name);
    // Date, UID, GID, and mode are left-aligned ASCII zeroes.
    for i in [16, 28, 34, 40] {
        header[i] = b'0';
    }
    write!(&mut header[48..58], "{size}").unwrap();
    header[58..].copy_from_slice(b"`\n");
}

// Section name, alignment bits, contents and relocations.
type Section<'a> = ([u8; 8], u32, &'a [u8], &'a [Reloc]);

// The small descriptor objects only need initialized writable sections,
// image-relative relocations, and symbols at offset zero.
fn descriptor_object(sections: &[Section<'_>], symbols: &[(&[u8], u16, u8)]) -> Vec<u8> {
    let mut buf = vec![0; size_of::<FileHeader>() + size_of::<SectionHeader>() * sections.len()];
    for (i, &(name, align, data, relocs)) in sections.iter().enumerate() {
        let mut header = SectionHeader {
            name,
            size: U32::new(data.len() as u32),
            data_offset: U32::new(buf.len() as u32),
            characteristics: U32::new(
                IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE | align,
            ),
            ..Default::default()
        };
        buf.extend_from_slice(data);
        if !relocs.is_empty() {
            header.num_relocs.set(relocs.len() as u16);
            header.reloc_offset.set(buf.len() as u32);
            for r in relocs {
                buf.extend_from_slice(r.as_bytes());
            }
        }
        header.write(&mut buf[size_of::<FileHeader>() + i * size_of::<SectionHeader>()..]);
    }

    FileHeader {
        machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
        num_sections: U16::new(sections.len() as u16),
        symbol_offset: U32::new(buf.len() as u32),
        num_symbols: U32::new(symbols.len() as u32),
        ..Default::default()
    }
    .write(&mut buf);

    let mut strings = vec![0; 4];
    for &(name, section, class) in symbols {
        let mut sym = Symbol16 {
            section_number: U16::new(section),
            storage_class: class,
            ..Default::default()
        };
        if name.len() <= 8 {
            sym.name[..name.len()].copy_from_slice(name);
        } else {
            write_ul32(&mut sym.name[4..], strings.len() as u32);
            strings.extend_from_slice(name);
            strings.push(0);
        }
        buf.extend_from_slice(sym.as_bytes());
    }
    let length = strings.len() as u32;
    write_ul32(&mut strings, length);
    buf.extend_from_slice(&strings);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_common::bytes::cstr_at;
    use mold_common::endian::{read_ub32, read_ul16, read_ul32};

    fn export(name: &str) -> Export {
        Export { name: name.into(), target: name.into(), ..Default::default() }
    }

    #[test]
    fn export_directory() {
        let entries = [
            Export { forward_to: Some("other.#1".into()), ..export("z") },
            Export { noname: true, ordinal: Some(12), ..export("hidden") },
            Export { private: true, ordinal: Some(9), ..export("private") },
            Export { target: "real".into(), ..export("alias") },
            export("private"),
        ];
        let exports = Exports::new(b"dir\\foo.dll", &entries, 123).unwrap();
        let mut buf = vec![0xcc; exports.size() as usize];
        let rva = 0x5000;
        exports
            .write(&mut buf, rva, |name| match name {
                b"real" => Some(0x1010),
                b"hidden" => Some(0x1020),
                b"private" => Some(0x1030),
                _ => None,
            })
            .unwrap();

        let word = |i| read_ul32(&buf[i..]);
        let offset = |i| (word(i) - rva) as usize;
        assert_eq!(word(4), 123);
        assert_eq!(cstr_at(&buf, offset(12)), b"foo.dll");
        assert_eq!(word(16), 9);
        assert_eq!(word(20), 6);
        assert_eq!(word(24), 3);

        let addresses = offset(28);
        assert_eq!(word(addresses), 0x1030);
        assert_eq!(word(addresses + 4), 0);
        assert_eq!(word(addresses + 8), 0);
        assert_eq!(word(addresses + 12), 0x1020);
        assert_eq!(word(addresses + 16), 0x1010);
        assert_eq!(cstr_at(&buf, offset(addresses + 20)), b"other.#1");
        let names = offset(32);
        let ordinals = offset(36);
        for (i, (name, slot)) in [("alias", 4), ("private", 0), ("z", 5)].iter().enumerate() {
            assert_eq!(cstr_at(&buf, offset(names + i * 4)), name.as_bytes());
            assert_eq!(read_ul16(&buf[ordinals + i * 2..]), *slot);
        }
    }

    #[test]
    fn check_ordinals() {
        let last = Export { ordinal: Some(65535), ..export("last") };
        let duplicate = Export { ordinal: Some(65535), ..export("dup") };
        assert!(Exports::new(b"a.dll", &[last.clone(), duplicate], 0).is_err());
        assert!(Exports::new(b"a.dll", &[last, export("overflow")], 0).is_err());
        let no_ordinal = Export { noname: true, ..export("foo") };
        assert!(Exports::new(b"a.dll", &[no_ordinal], 0).is_err());
        let empty = Exports::new(b"a.dll", &[], 0).unwrap();
        assert_eq!(empty.size(), 0);
    }

    #[test]
    fn ordinal_only() {
        let e = Export { noname: true, ordinal: Some(65535), ..export("last") };
        let exports = Exports::new(b"ord.dll", &[e], 0).unwrap();
        let mut buf = vec![0xcc; exports.size() as usize];
        exports.write(&mut buf, 0x2000, |_| Some(0x1000)).unwrap();
        assert_eq!(read_ul32(&buf[16..]), 65535);
        assert_eq!(read_ul32(&buf[20..]), 1);
        assert_eq!(read_ul32(&buf[24..]), 0);
        for i in [32, 36] {
            assert!((0x2000..0x2000 + exports.size()).contains(&read_ul32(&buf[i..])));
        }
    }

    fn member(buf: &[u8], offset: usize) -> &[u8] {
        let hdr = &buf[offset..offset + 60];
        assert_eq!(&hdr[58..], b"`\n");
        let len: usize = std::str::from_utf8(&hdr[48..58]).unwrap().trim().parse().unwrap();
        &buf[offset + 60..offset + 60 + len]
    }

    #[test]
    fn import_library() {
        let dll = b"test-with-a-long-name.dll";
        let entries = [
            Export { private: true, ..export("A") },
            Export { data: true, ..export("B") },
            Export { constant: true, ..export("C") },
            Export { noname: true, ordinal: Some(23), ..export("D") },
            Export { import_symbol: Some("sym".into()), ..export("E") },
        ];
        let exports = Exports::new(dll, &entries, 0).unwrap();
        let (index, objects) = exports.import_library().finish().unwrap();
        let buf = [index, objects].concat();
        assert_eq!(&buf[..8], b"!<arch>\n");
        let first = member(&buf, 8);
        let second = member(&buf, 68 + first.len());
        let long_names = member(&buf, 128 + first.len() + second.len());
        assert_eq!(cstr_at(long_names, 0), dll);

        // Both indices identify the same member for every symbol.
        let n = read_ub32(first) as usize;
        let m = read_ul32(second) as usize;
        assert_eq!((m, n), (7, 10));
        let indices = 8 + m * 4;
        let names = &second[indices + n * 2..];
        assert_eq!(read_ul32(&second[indices - 4..]) as usize, n);
        let off = |i: usize| read_ul32(&second[4 + i * 4..]) as usize;
        let symbol = |i: usize| read_ub32(&first[4 + i * 4..]) as usize;
        let first_names = first[4 + n * 4..].split(|&c| c == 0).take(n);
        let mut map: Vec<_> = first_names.zip((0..n).map(symbol)).collect();
        map.sort_unstable();
        let mut second_names = names.split(|&c| c == 0);
        for (i, (name, pos)) in map.into_iter().enumerate() {
            assert_eq!(second_names.next(), Some(name));
            let slot = read_ul16(&second[indices + i * 2..]) as usize;
            assert_eq!(off(slot - 1), pos);
        }

        let obj = CoffObject::parse(member(&buf, off(0))).unwrap();
        assert_eq!(obj.section_name(&obj.sections[0]).unwrap(), b".idata$2");
        assert_eq!(obj.relocations(&obj.sections[0]).unwrap().len(), 3);
        assert_eq!(cstr_at(obj.section_data(&obj.sections[1]).unwrap(), 0), dll);
        for i in [1, 2] {
            CoffObject::parse(member(&buf, off(i))).unwrap();
        }
        let import = |i| ImportObject::parse(member(&buf, off(i))).unwrap();
        assert_eq!(import(3).ty, IMPORT_DATA);
        assert_eq!(import(3).name, b"B");
        assert_eq!(import(3).hint, 1);
        assert_eq!(import(4).ty, IMPORT_CONST);
        assert_eq!(import(5).name_type, IMPORT_ORDINAL);
        assert_eq!(import(5).hint, 23);
        assert_eq!(import(6).name, b"sym");
        assert_eq!(import(6).import_name, b"E");
        assert_eq!(import(6).dll, dll);
    }
}
