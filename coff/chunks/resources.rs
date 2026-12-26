//! Resource files, manifests and the PE .rsrc section.
//!
//! A .res file is a sequence of resources. The loader searches a sorted
//! three-level directory instead, keyed by type, name and language in that
//! order. Build just one tree for all inputs so that e.g. the languages of
//! the same dialog can come from different files.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};
use mold_common::fatal;

use crate::arch::Target;
use crate::coff::{CoffObject, FileType, IMAGE_REL_AMD64_ADDR32NB, get_file_type};
use crate::context::Context;
use crate::input_files::FileKind;
use crate::manifest;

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

const TAG: u32 = 1 << 31;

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
            sizes.tables += 16;
        }
        let entry = self.children.entry(key);
        if let Entry::Vacant(v) = &entry {
            sizes.tables += 8;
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
        for file in ctx.files.iter().filter(|f| f.alive) {
            let result = match file.kind {
                FileKind::Resource => resources.parse(file.input.data, &file.input.to_string()),
                FileKind::ResourceObject(obj) => {
                    resources.parse_coff(&obj, &file.input.to_string())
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

        self.sizes.descriptors += 16;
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
    fn parse_coff(&mut self, obj: &CoffObject<'_>, filename: &str) -> Result<(), String> {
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
            if rel.ty.get() != IMAGE_REL_AMD64_ADDR32NB {
                return Err("expected ADDR32NB relocation in .rsrc$01".to_owned());
            }
            let i = rel.symbol.get() as usize;
            let sym = obj.symbols.get(i).ok_or("invalid resource symbol")?;
            if sym.section_number() != data_section {
                return Err("resource relocation outside .rsrc$02".to_owned());
            }
            offsets.insert(rel.offset.get(), sym.value());
        }

        for (ty, names) in entries(tree, TAG)? {
            let ty = key(tree, ty)?;
            for (name, languages) in entries(tree, names)? {
                let name = key(tree, name)?;
                for (language, entry) in entries(tree, languages)? {
                    if entry & TAG != 0 {
                        return Err("expected a resource data entry".to_owned());
                    }
                    let desc = slice(tree, entry, 16)?;
                    let symbol = offsets.remove(&entry).ok_or("missing resource relocation")?;
                    let offset =
                        symbol.checked_add(read_ul32(desc)).ok_or("bad resource offset")?;
                    let bytes = slice(data, offset, read_ul32(&desc[4..]) as usize)?;
                    let codepage = read_ul32(&desc[8..]);
                    self.insert(
                        ty.clone(),
                        name.clone(),
                        key(tree, language)?,
                        bytes,
                        codepage,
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

fn entries(
    tree: &[u8],
    offset: u32,
) -> Result<impl Iterator<Item = (u32, u32)> + '_, &'static str> {
    if offset & TAG == 0 {
        return Err("expected a resource subdirectory");
    }
    let pos = offset & !TAG;
    let header = slice(tree, pos, 16)?;
    let count = read_ul16(&header[12..]) as usize + read_ul16(&header[14..]) as usize;
    let entries = slice(tree, pos + 16, count * 8)?;
    Ok(entries.as_chunks::<8>().0.iter().map(|e| (read_ul32(e), read_ul32(&e[4..]))))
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
    // All offsets except IMAGE_RESOURCE_DATA_ENTRY's data RVA are relative
    // to the beginning of the resource directory. Reserve a directory in
    // full before laying out its children.
    fn directory<T>(&mut self, dir: &Directory<T>, child: impl Fn(&mut Self, &T) -> u32) -> u32 {
        let pos = self.table;
        self.table += 16 + dir.children.len() * 8;
        write_ul16(&mut self.buf[pos + 12..], dir.num_names);
        write_ul16(&mut self.buf[pos + 14..], dir.num_ids);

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
            let target = child(self, value);
            let p = pos + 16 + i * 8;
            write_ul32(&mut self.buf[p..], name);
            write_ul32(&mut self.buf[p + 4..], target);
        }
        TAG | pos as u32
    }

    fn resource(&mut self, res: &Resource) -> u32 {
        let pos = self.descriptor;
        self.descriptor += 16;
        write_ul32(&mut self.buf[pos..], self.rva + self.data as u32);
        write_ul32(&mut self.buf[pos + 4..], res.data.len() as u32);
        write_ul32(&mut self.buf[pos + 8..], res.codepage);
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
        assert_eq!(read_ul16(&bytes[12..]), 1);
        assert_eq!(read_ul16(&bytes[14..]), 1);
        let ty = read_ul32(&bytes[16..]);
        assert_ne!(ty & TAG, 0);
        let p = (ty & !TAG) as usize;
        assert_eq!(&bytes[p..p + 4], &[1, 0, 0x2e, 0x7a]);
        let names = &bytes[(read_ul32(&bytes[20..]) & !TAG) as usize..];
        let langs = &bytes[(read_ul32(&names[20..]) & !TAG) as usize..];
        assert_eq!(read_ul32(&langs[16..]), 0x411);
        assert_eq!(read_ul32(&bytes[24..]), 10);
        let names = &bytes[(read_ul32(&bytes[28..]) & !TAG) as usize..];
        assert_eq!(read_ul32(&names[16..]), 7);
        let langs = &bytes[(read_ul32(&names[20..]) & !TAG) as usize..];
        assert_eq!(read_ul32(&langs[16..]), 0x409);
        assert_eq!(read_ul32(&langs[24..]), 0x40c);
        let data = &bytes[read_ul32(&langs[20..]) as usize..];
        let off = (read_ul32(data) - BASE) as usize;
        assert_eq!(off % 8, 0);
        assert_eq!(read_ul32(&data[4..]), 5);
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
        assert_eq!(read_ul32(&bytes[16..]), 24);
        assert_eq!(read_ul32(&bytes[40..]), 2);
        assert_eq!(read_ul32(&bytes[64..]), 0x409);
        let start = (read_ul32(&bytes[72..]) - BASE) as usize;
        let len = read_ul32(&bytes[76..]) as usize;
        let xml = std::str::from_utf8(&bytes[start..start + len]).unwrap();
        assert_eq!(xml.matches("<dependency>").count(), 1);
        assert!(xml.contains("level=\"asInvoker\""));
        assert!(xml.contains("name='Example'"));
    }
}
