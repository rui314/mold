//! Resource files, manifests and the PE .rsrc section.
//!
//! A .res file is a sequence of resources. The loader searches a sorted
//! three-level directory instead, keyed by type, name and language in that
//! order. Build just one tree for all inputs so that e.g. the languages of
//! the same dialog can come from different files.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use mold_common::endian::{read_ul16, read_ul32, write_ul16};
use mold_common::fatal;

use crate::arch::Target;
use crate::coff::*;
use crate::context::Context;
use crate::input_files::FileKind;
use crate::manifest;

const DIRECTORY_SIZE: usize = size_of::<ResourceDirectory>();
const ENTRY_SIZE: usize = size_of::<ResourceDirectoryEntry>();
const DATA_ENTRY_SIZE: usize = size_of::<ResourceDataEntry>();
const TAG: u32 = 1 << 31;

// Keys in PE directories are ordered with strings first, then numeric
// IDs. Keep strings as UTF-16 throughout, including when comparing them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Name(Box<[u16]>),
    Id(u32),
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Key::Name(s) => write!(f, "{:?}", String::from_utf16_lossy(s)),
            Key::Id(n) => write!(f, "{n}"),
        }
    }
}

#[derive(Default)]
struct Resource {
    source: String,
    data: Box<[u8]>,
    codepage: u32,
}

#[derive(Default)]
struct Directory<T> {
    children: BTreeMap<Key, T>,
    num_names: u16,
    num_ids: u16,
}

#[derive(Default)]
pub struct Resources {
    types: Directory<Directory<Directory<Resource>>>,
    sizes: Sizes,
}

// Sizes of the four consecutive parts of .rsrc. Only the data itself can
// be above 2 GiB, since the high bit in directory offsets is a tag.
#[derive(Default)]
struct Sizes {
    tables: u64,
    strings: u64,
    descriptors: u64,
    data: u64,
}

impl Sizes {
    fn descriptors_offset(&self) -> u64 {
        (self.tables + self.strings).next_multiple_of(4)
    }

    fn data_offset(&self) -> u64 {
        (self.descriptors_offset() + self.descriptors).next_multiple_of(8)
    }
}

impl<T> Directory<T> {
    fn entry(&mut self, key: Key, sizes: &mut Sizes) -> Result<Entry<'_, Key, T>, String> {
        if self.children.is_empty() {
            sizes.tables += DIRECTORY_SIZE as u64;
        }
        let entry = self.children.entry(key);
        if let Entry::Vacant(v) = &entry {
            sizes.tables += ENTRY_SIZE as u64;
            let count = match v.key() {
                Key::Name(s) => {
                    sizes.strings += 2 * (1 + s.len() as u64);
                    &mut self.num_names
                }
                Key::Id(_) => &mut self.num_ids,
            };
            *count = count.checked_add(1).ok_or("too many resource directory entries")?;
        }
        Ok(entry)
    }
}

impl Resources {
    pub fn collect<E: Target>(ctx: &Context<E>) -> Self {
        let mut resources = Self::default();
        for file in ctx.other_files() {
            let result = match file.kind {
                FileKind::Resource => resources.parse(file.input.data, &file.input.to_string()),
                FileKind::ResourceObject(obj) => {
                    resources.parse_coff::<E>(&obj, &file.input.to_string())
                }
                _ => continue,
            };
            result.unwrap_or_else(|e| fatal!("{}: {e}", file.input));
        }

        if let Some((id, xml)) = manifest::create(&ctx.args) {
            const RT_MANIFEST: u32 = 24;
            const EN_US: u32 = 0x0409;
            resources
                .insert(
                    Key::Id(RT_MANIFEST),
                    Key::Id(id.into()),
                    Key::Id(EN_US),
                    &xml,
                    0,
                    "<generated manifest>",
                )
                .unwrap_or_else(|e| fatal!("{e}"));
        }
        resources
    }

    fn insert(
        &mut self,
        ty: Key,
        name: Key,
        language: Key,
        data: &[u8],
        codepage: u32,
        source: &str,
    ) -> Result<(), String> {
        if let Some(prev) = self
            .types
            .children
            .get(&ty)
            .and_then(|dir| dir.children.get(&name))
            .and_then(|dir| dir.children.get(&language))
        {
            return Err(format!(
                "duplicate resource: type {ty}, name {name}, language {language} in {} and {source}",
                prev.source,
            ));
        }

        let names = self.types.entry(ty, &mut self.sizes)?.or_default();
        let languages = names.entry(name, &mut self.sizes)?.or_default();
        let entry = languages.entry(language, &mut self.sizes)?;

        self.sizes.descriptors += DATA_ENTRY_SIZE as u64;
        self.sizes.data += (data.len() as u64).next_multiple_of(8);
        if self.sizes.data_offset() > u64::from(TAG)
            || self.sizes.data_offset() + self.sizes.data > u64::from(u32::MAX)
        {
            return Err("resource section too large".to_owned());
        }

        entry.or_insert_with(|| Resource {
            source: source.to_owned(),
            data: data.into(),
            codepage,
        });
        Ok(())
    }

    /// Read a resource compiler's .res file. Its signature is a 32-byte
    /// null resource, even if there are no actual resources.
    fn parse(&mut self, bytes: &[u8], filename: &str) -> Result<(), String> {
        if bytes.len() < 32 || get_file_type(bytes) != FileType::Resource {
            return Err("invalid .res file header".to_owned());
        }

        let mut rest = &bytes[32..];
        while !rest.is_empty() {
            let offset = bytes.len() - rest.len();
            let (header, data, next) = read_entry(rest)
                .map_err(|err| format!("invalid resource at offset {offset:#x}: {err}"))?;
            self.insert(
                header.ty,
                header.name,
                Key::Id(header.language as u32),
                data,
                0,
                filename,
            )?;
            rest = next;
        }
        Ok(())
    }

    // cvtres puts the directory in .rsrc$01 and uses relocations
    // to refer to the resource data in .rsrc$02.
    fn parse_coff<E: Target>(
        &mut self,
        obj: &CoffObject<'_>,
        filename: &str,
    ) -> Result<(), String> {
        let mut directory = None;
        let mut data = None;
        for (i, section) in obj.sections.iter().enumerate() {
            match obj.section_name(section)? {
                b".rsrc$01" => directory = Some(section),
                b".rsrc$02" => data = Some((i as i32 + 1, obj.section_data(section)?)),
                _ => {}
            }
        }
        let section = directory.ok_or("missing .rsrc$01 section")?;
        let tree = obj.section_data(section)?;
        let (data_section, data) = data.ok_or("missing .rsrc$02 section")?;

        // cvtres need not sort the relocations by offset.
        let mut offsets = HashMap::new();
        for rel in obj.relocations(section)? {
            if rel.ty.get() != E::ADDR32NB_RELOCATION {
                return Err("expected ADDR32NB relocation in .rsrc$01".to_owned());
            }
            let i = rel.symbol.get() as usize;
            let sym = obj.symbols.get(i).ok_or("invalid resource symbol")?;
            if sym.section_number() != data_section {
                return Err("resource relocation outside .rsrc$02".to_owned());
            }
            offsets.insert(rel.offset.get(), sym.value());
        }

        for type_entry in entries(tree, TAG)? {
            let ty = key(tree, type_entry.name.get())?;
            for name_entry in entries(tree, type_entry.offset.get())? {
                let name = key(tree, name_entry.name.get())?;
                for lang in entries(tree, name_entry.offset.get())? {
                    let entry = lang.offset.get();
                    let desc = data_entry(tree, entry)?;
                    let symbol = offsets.remove(&entry).ok_or("missing resource relocation")?;
                    let offset = symbol.checked_add(desc.rva.get()).ok_or("bad resource offset")?;
                    let bytes = slice(data, offset, desc.size.get() as usize)?;
                    self.insert(
                        ty.clone(),
                        name.clone(),
                        key(tree, lang.name.get())?,
                        bytes,
                        desc.codepage.get(),
                        filename,
                    )?;
                }
            }
        }
        if !offsets.is_empty() {
            return Err("unused relocations in .rsrc$01".to_owned());
        }
        Ok(())
    }

    pub fn size(&self) -> u32 {
        (self.sizes.data_offset() + self.sizes.data) as u32
    }

    /// Write the resource directory at the given RVA, including its data.
    pub fn write(&self, buf: &mut [u8], rva: u32) {
        if self.types.children.is_empty() {
            return;
        }

        let buf = &mut buf[..self.size() as usize];
        buf.fill(0);
        let mut out = Writer {
            buf,
            rva,
            table: 0,
            string: self.sizes.tables as usize,
            descriptor: self.sizes.descriptors_offset() as usize,
            data: self.sizes.data_offset() as usize,
        };
        out.directory(&self.types, |out, names| {
            out.directory(names, |out, languages| {
                out.directory(languages, |out, resource| out.resource(resource))
            })
        });
        debug_assert_eq!(out.table, self.sizes.tables as usize);
        debug_assert_eq!(out.data, self.size() as usize);
    }
}

struct Header {
    ty: Key,
    name: Key,
    language: u16,
}

fn read_entry(bytes: &[u8]) -> Result<(Header, &[u8], &[u8]), &'static str> {
    if bytes.len() < 8 {
        return Err("truncated header");
    }
    let data_size = read_ul32(bytes) as usize;
    let header_size = read_ul32(&bytes[4..]) as usize;
    if !(28..=bytes.len()).contains(&header_size) || !header_size.is_multiple_of(4) {
        return Err("bad header size");
    }

    // The two keys are variable length, then padding to a DWORD boundary,
    // then a fixed 16-byte suffix. Of the latter only LanguageId is used.
    let mut keys = &bytes[8..header_size - 16];
    let ty = read_key(&mut keys)?;
    let name = read_key(&mut keys)?;
    let suffix = (header_size - 16 - keys.len()).next_multiple_of(4);
    let language = read_ul16(&bytes[suffix + 6..]);

    let (data, rest) = bytes[header_size..].split_at_checked(data_size).ok_or("truncated data")?;
    let padding = data_size.wrapping_neg() & 3;
    Ok((Header { ty, name, language }, data, rest.get(padding..).unwrap_or_default()))
}

fn read_key(bytes: &mut &[u8]) -> Result<Key, &'static str> {
    let mut next = || {
        let (word, tail) = bytes.split_at_checked(2).ok_or("truncated name")?;
        *bytes = tail;
        Ok::<_, &'static str>(read_ul16(word))
    };

    let mut word = next()?;
    if word == 0xffff {
        return Ok(Key::Id(next()? as u32));
    }
    let mut text = Vec::new();
    while word != 0 {
        if text.len() == u16::MAX as usize {
            return Err("name too long");
        }
        text.push(word);
        word = next()?;
    }
    Ok(Key::Name(text.into_boxed_slice()))
}

fn slice(bytes: &[u8], pos: u32, size: usize) -> Result<&[u8], &'static str> {
    bytes.get(pos as usize..).and_then(|b| b.get(..size)).ok_or("invalid resource range")
}

fn entries(tree: &[u8], offset: u32) -> Result<&[ResourceDirectoryEntry], &'static str> {
    if offset & TAG == 0 {
        return Err("expected a resource subdirectory");
    }
    let pos = offset & !TAG;
    let dir = record_from_bytes::<ResourceDirectory>(slice(tree, pos, DIRECTORY_SIZE)?);
    let count = dir.num_names.get() as usize + dir.num_ids.get() as usize;
    Ok(records_from_bytes(slice(tree, pos + DIRECTORY_SIZE as u32, count * ENTRY_SIZE)?))
}

fn data_entry(tree: &[u8], offset: u32) -> Result<&ResourceDataEntry, &'static str> {
    if offset & TAG != 0 {
        return Err("expected a resource data entry");
    }
    Ok(record_from_bytes(slice(tree, offset, DATA_ENTRY_SIZE)?))
}

fn key(tree: &[u8], field: u32) -> Result<Key, &'static str> {
    if field & TAG == 0 {
        return Ok(Key::Id(field));
    }
    let pos = field & !TAG;
    let len = read_ul16(slice(tree, pos, 2)?);
    let name = slice(tree, pos + 2, 2 * len as usize)?;
    Ok(Key::Name(name.as_chunks::<2>().0.iter().map(|c| read_ul16(c)).collect()))
}

struct Writer<'a> {
    buf: &'a mut [u8],
    rva: u32,
    table: usize,
    string: usize,
    descriptor: usize,
    data: usize,
}

impl Writer<'_> {
    // All offsets except ResourceDataEntry's data RVA are relative
    // to the beginning of the resource directory. Reserve a directory in
    // full before laying out its children.
    fn directory<T>(&mut self, dir: &Directory<T>, child: impl Fn(&mut Self, &T) -> u32) -> u32 {
        let pos = self.table;
        let entries = pos + DIRECTORY_SIZE;
        self.table = entries + dir.children.len() * ENTRY_SIZE;
        ResourceDirectory {
            num_names: U16::new(dir.num_names),
            num_ids: U16::new(dir.num_ids),
            ..Default::default()
        }
        .write(&mut self.buf[pos..]);

        for (i, (key, value)) in dir.children.iter().enumerate() {
            let name = match key {
                Key::Id(id) => *id,
                Key::Name(s) => {
                    let offset = self.string;
                    write_ul16(&mut self.buf[offset..], s.len() as u16);
                    self.string += 2;
                    for &c in s {
                        write_ul16(&mut self.buf[self.string..], c);
                        self.string += 2;
                    }
                    TAG | offset as u32
                }
            };
            let offset = child(self, value);
            ResourceDirectoryEntry { name: U32::new(name), offset: U32::new(offset) }
                .write(&mut self.buf[entries + i * ENTRY_SIZE..]);
        }
        TAG | pos as u32
    }

    fn resource(&mut self, res: &Resource) -> u32 {
        let pos = self.descriptor;
        self.descriptor += DATA_ENTRY_SIZE;
        ResourceDataEntry {
            rva: U32::new(self.rva + self.data as u32),
            size: U32::new(res.data.len() as u32),
            codepage: U32::new(res.codepage),
            ..Default::default()
        }
        .write(&mut self.buf[pos..]);
        self.buf[self.data..self.data + res.data.len()].copy_from_slice(&res.data);
        self.data += res.data.len().next_multiple_of(8);
        pos as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;
    use crate::cmdline::{Args, Manifest};

    const BASE: u32 = 0x6000;

    fn resource_file(ty: &[u16], name: &[u16], lang: u16, data: &[u8]) -> Vec<u8> {
        let mut file = vec![0; 32];
        file[..16].copy_from_slice(b"\0\0\0\0\x20\0\0\0\xff\xff\0\0\xff\xff\0\0");
        file.extend_from_slice(&(data.len() as u32).to_le_bytes());
        let header_size = (24 + (ty.len() + name.len()) * 2).next_multiple_of(4);
        file.extend_from_slice(&(header_size as u32).to_le_bytes());
        for word in ty.iter().chain(name) {
            file.extend_from_slice(&word.to_le_bytes());
        }
        file.resize(32 + header_size, 0);
        write_ul16(&mut file[32 + header_size - 10..], lang);
        file.extend_from_slice(data);
        file.resize(file.len().next_multiple_of(4), 0);
        file
    }

    fn write(resources: &Resources) -> Vec<u8> {
        let mut bytes = vec![0xff; resources.size() as usize];
        resources.write(&mut bytes, BASE);
        bytes
    }

    #[test]
    fn named_and_numeric_resources() {
        // Odd number of words in the two keys requires padding before LanguageId.
        let named = resource_file(&[0x7a2e, 0], &[65, 66, 0], 0x411, b"abc");
        let english = resource_file(&[0xffff, 10], &[0xffff, 7], 0x409, b"hello");
        let french = resource_file(&[0xffff, 10], &[0xffff, 7], 0x40c, b"bonjour");
        let mut a = Resources::default();
        let mut b = Resources::default();
        for file in [&named, &french, &english] {
            a.parse(file, "a.res").unwrap();
        }
        for file in [&english, &named, &french] {
            b.parse(file, "b.res").unwrap();
        }
        let bytes = write(&a);
        assert_eq!(bytes, write(&b));
        let dir = record_from_bytes::<ResourceDirectory>(&bytes);
        assert_eq!(dir.num_names.get(), 1);
        assert_eq!(dir.num_ids.get(), 1);

        let types = entries(&bytes, TAG).unwrap();
        assert_eq!(key(&bytes, types[0].name.get()).unwrap(), Key::Name(Box::new([0x7a2e])));
        let names = entries(&bytes, types[0].offset.get()).unwrap();
        assert_eq!(key(&bytes, names[0].name.get()).unwrap(), Key::Name(Box::new([65, 66])));
        let langs = entries(&bytes, names[0].offset.get()).unwrap();
        assert_eq!(langs[0].name.get(), 0x411);

        assert_eq!(types[1].name.get(), 10);
        let names = entries(&bytes, types[1].offset.get()).unwrap();
        assert_eq!(names[0].name.get(), 7);
        let langs = entries(&bytes, names[0].offset.get()).unwrap();
        assert_eq!(langs[0].name.get(), 0x409);
        assert_eq!(langs[1].name.get(), 0x40c);
        let data = data_entry(&bytes, langs[0].offset.get()).unwrap();
        let off = (data.rva.get() - BASE) as usize;
        assert_eq!(off % 8, 0);
        assert_eq!(data.size.get(), 5);
        assert_eq!(&bytes[off..off + 8], b"hello\0\0\0");

        let err = a.parse(&english, "dup.res").unwrap_err();
        assert!(err.contains("a.res") && err.contains("dup.res"));
    }

    #[test]
    fn truncated_resources() {
        let bytes = resource_file(&[0xffff, 10], &[0xffff, 2], 0x409, b"data");
        for n in 0..bytes.len() {
            let mut tree = Resources::default();
            let result = tree.parse(&bytes[..n], "test.res");
            assert_eq!(result.is_ok(), n == 32);
            assert!(write(&tree).is_empty());
        }
        let bad_name = resource_file(&[0xffff, 1], &[65, 66], 0x409, b"data");
        assert!(Resources::default().parse(&bad_name, "bad.res").is_err());
    }

    #[test]
    fn truncated_directory() {
        let dir = ResourceDirectory { num_ids: U16::new(1), ..Default::default() };
        assert!(entries(&[], TAG).is_err());
        assert!(entries(dir.as_bytes(), TAG).is_err());
        assert!(data_entry(&[0; DATA_ENTRY_SIZE - 1], 0).is_err());
    }

    #[test]
    fn manifest() {
        let dep = "type='win32' name='Example' version='1.0.0.0'".to_owned();
        let mut args = Args {
            manifest: Manifest::No,
            manifest_uac: Some(("asInvoker".to_owned(), "false".to_owned())),
            ..Default::default()
        };
        args.directives.manifest_dependencies.push(dep.clone());
        let mut ctx = Context::<X86_64>::new(args);
        assert_eq!(Resources::collect(&ctx).size(), 0);

        ctx.args.manifest = Manifest::Embed(2);
        ctx.args.directives.manifest_dependencies.push(dep);
        let bytes = write(&Resources::collect(&ctx));
        let types = entries(&bytes, TAG).unwrap();
        assert_eq!(types[0].name.get(), 24);
        let names = entries(&bytes, types[0].offset.get()).unwrap();
        assert_eq!(names[0].name.get(), 2);
        let langs = entries(&bytes, names[0].offset.get()).unwrap();
        assert_eq!(langs[0].name.get(), 0x409);
        let data = data_entry(&bytes, langs[0].offset.get()).unwrap();
        let start = (data.rva.get() - BASE) as usize;
        let len = data.size.get() as usize;
        let xml = std::str::from_utf8(&bytes[start..start + len]).unwrap();
        assert_eq!(xml.matches("<dependency>").count(), 1);
        assert!(xml.contains("level=\"asInvoker\""));
        assert!(xml.contains("name='Example'"));
    }
}
