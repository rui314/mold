//! Resource files, manifests and the PE .rsrc section.
//!
//! A .res file is a sequence of resources. The loader searches a sorted
//! three-level directory instead, keyed by type, name and language in that
//! order. Build just one tree for all inputs so that e.g. the languages of
//! the same dialog can come from different files.

mod manifest;
mod object;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;

use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};

use crate::coff::{FileType, get_file_type};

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
    pub fn parse(&mut self, bytes: &[u8], filename: &str) -> Result<(), String> {
        if bytes.len() < 32 || get_file_type(bytes) != FileType::Resource {
            return Err(format!("{filename}: invalid .res file header"));
        }

        let mut rest = &bytes[32..];
        while !rest.is_empty() {
            let offset = bytes.len() - rest.len();
            let (header, data, next) = read_entry(rest).map_err(|err| {
                format!("{filename}: invalid resource at offset {offset:#x}: {err}")
            })?;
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
