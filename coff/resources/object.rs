//! cvtres encodes a resource directory in .rsrc$01 with relocations
//! pointing into .rsrc$02. Recover its resources so they can be merged
//! with resources from other objects, .res files and /manifest:embed.

use std::collections::HashMap;

use mold_common::endian::{read_ul16, read_ul32};

use super::{Key, Resources, TAG};
use crate::coff::{CoffObject, IMAGE_REL_AMD64_ADDR32NB};

impl Resources {
    pub fn parse_coff(&mut self, obj: &CoffObject<'_>, filename: &str) -> Result<(), String> {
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

        // Resource objects bypass the regular symbol table. Check that
        // a relocation cannot refer to an auxiliary record, even if its
        // bytes happen to name the right section.
        let mut primary = vec![false; obj.symbols.len()];
        for (i, _) in obj.symbols.iter() {
            primary[i] = true;
        }

        // cvtres need not sort the relocations by offset.
        let mut offsets = HashMap::new();
        for rel in obj.relocations(section)? {
            if rel.ty.get() != IMAGE_REL_AMD64_ADDR32NB {
                return Err("expected ADDR32NB relocation in .rsrc$01".to_owned());
            }
            let i = rel.symbol.get() as usize;
            let sym = obj.symbols.get(i).filter(|_| primary[i]).ok_or("invalid resource symbol")?;
            if sym.section_number() != data_section {
                return Err("resource relocation outside .rsrc$02".to_owned());
            }
            if offsets.insert(rel.offset.get(), sym.value()).is_some() {
                return Err("duplicate resource relocation".to_owned());
            }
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
