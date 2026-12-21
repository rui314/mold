//! Reads the optional LLVM IR symbol table. We only need to recognize the
//! block encodings used by LLVM's BitcodeWriter::writeBlob. If either table
//! is absent or in an unfamiliar encoding, read the IR through libLTO.

use mold_common::endian::{read_ul16, read_ul32, read_ul64};

use super::Module;
use crate::symbol::{Kind, ParsedSymbol};

/// LLVM emits the same abbreviation for both tables. In the first 24 bits
/// it defines a record (literal 1, blob), then uses that abbreviation.
/// The blob size follows in VBR6, then the data at the next word boundary.
fn blob(data: &[u8]) -> Option<&[u8]> {
    data.strip_prefix(b"\x12\x03\x94")?;
    let mut size = 0u64;
    for i in 0..7 {
        let bit = 24 + 6 * i;
        let byte = bit / 8;
        let group = read_ul16(data.get(byte..byte + 2)?) >> (bit % 8);
        size |= u64::from(group & 31) << (5 * i);
        if group & 32 == 0 {
            let start = (bit + 6).div_ceil(32) * 4;
            return data.get(start..)?.get(..usize::try_from(size).ok()?);
        }
    }
    None
}

/// Skip all top-level blocks other than SYMTAB and STRTAB by their word
/// counts. In LLVM-produced files the block id and new code width always
/// fit in the first VBR8 and VBR4 groups, respectively.
fn tables(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut data = data.strip_prefix(super::BITCODE)?;
    let mut symtab = None;
    let mut strtab = None;
    while !data.is_empty() {
        let header = data.get(..8)?;
        let code = read_ul32(header);
        if code & 3 != 1 || code >> 2 & 0x80 != 0 || code >> 10 >= 8 {
            return None;
        }
        let size = (read_ul32(&header[4..]) as usize).checked_mul(4)?;
        let (block, rest) = data[8..].split_at_checked(size)?;
        match code >> 2 & 0x7f {
            23 if code >> 10 == 3 => strtab = blob(block),
            25 if code >> 10 == 3 => symtab = blob(block),
            _ => {}
        }
        data = rest;
    }
    Some((symtab?, strtab?))
}

fn string(data: &[u8], strtab: &'static [u8]) -> Option<&'static [u8]> {
    let offset = read_ul32(data) as usize;
    let size = read_ul32(&data[4..]) as usize;
    strtab.get(offset..)?.get(..size)
}

/// The producer string starts with LLVM_VERSION_STRING, which may have a
/// vendor suffix or be followed by a space and the LLVM revision.
pub(super) fn producer(data: &'static [u8]) -> Option<u32> {
    let (symtab, strtab) = tables(data)?;
    let version = string(symtab.get(4..12)?, strtab)?;
    std::str::from_utf8(version.split(|&b| b == b'.').next()?).ok()?.parse().ok()
}

/// Versions 3 and 4 of llvm/Object/IRSymtab.h have the same header and
/// symbol layout. Version 4 widened CommonSize in the "uncommon" record.
pub(super) fn read(data: &'static [u8]) -> Option<(&'static [u8], Module)> {
    let (symtab, strtab) = tables(data)?;
    let hdr = symtab.get(..76)?;
    let extra_size = match read_ul32(hdr) {
        3 => 24,
        4 => 28,
        _ => return None,
    };
    let triple = string(&hdr[44..], strtab)?;
    let directives = string(&hdr[60..], strtab)?;
    let start = read_ul32(&hdr[28..]) as usize;
    let count = read_ul32(&hdr[32..]) as usize;
    let records = symtab.get(start..)?.get(..count.checked_mul(24)?)?;
    let offset = read_ul32(&hdr[36..]) as usize;
    let num_extra = read_ul32(&hdr[40..]) as usize;
    let mut extra = symtab.get(offset..)?.get(..num_extra.checked_mul(extra_size)?)?;

    const HAS_UNCOMMON: u32 = 1 << 2;
    const UNDEFINED: u32 = 1 << 3;
    const WEAK: u32 = 1 << 4;
    const COMMON: u32 = 1 << 5;
    const INDIRECT: u32 = 1 << 6;
    const GLOBAL: u32 = 1 << 10;
    const FORMAT_SPECIFIC: u32 = 1 << 11;
    let mut symbols = Vec::with_capacity(count);
    for rec in records.as_chunks::<24>().0 {
        let flags = read_ul32(&rec[20..]);
        let uncommon = if flags & HAS_UNCOMMON != 0 {
            let (record, next) = extra.split_at_checked(extra_size)?;
            extra = next;
            Some(record)
        } else {
            None
        };
        if flags & (GLOBAL | FORMAT_SPECIFIC) != GLOBAL {
            continue;
        }
        let kind = if flags & UNDEFINED != 0 {
            if flags & WEAK != 0 { Kind::Optional } else { Kind::Undefined }
        } else if flags & COMMON != 0 {
            let size = if extra_size == 24 {
                read_ul32(uncommon?)
            } else {
                u32::try_from(read_ul64(uncommon?)).ok()?
            };
            Kind::Common(size)
        } else if read_ul32(&rec[16..]) != u32::MAX {
            // A COMDAT can have either strong or weak IR linkage.
            Kind::ComdatBitcode { alias: flags & INDIRECT != 0 }
        } else if flags & WEAK != 0 {
            Kind::WeakBitcode
        } else {
            Kind::Bitcode
        };
        symbols.push(ParsedSymbol::new(string(rec, strtab)?, symbols.len() as u32, kind));
    }
    Some((triple, Module { symbols, directives }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two small tables in the canonical encoding. Put the blob size in
    /// two VBR6 groups for the symbol table and one for the string table.
    fn sample(version: u32) -> Vec<u8> {
        let mut buf = Vec::from(super::super::BITCODE);
        // A 76-byte header, seven 24-byte symbols and one uncommon record.
        buf.extend(0x0c65u32.to_le_bytes());
        let (words, size) = if version == 3 { (70u32, 0x2c) } else { (71, 0x30) };
        buf.extend(words.to_le_bytes());
        buf.extend([0x12, 0x03, 0x94, size, 2, 0, 0, 0]);
        let mut hdr = [0u32; 19];
        hdr[0] = version;
        hdr[1..3].copy_from_slice(&[29, 2]);
        hdr[7..9].copy_from_slice(&[76, 7]);
        hdr[9..11].copy_from_slice(&[244, 1]);
        hdr[11..13].copy_from_slice(&[0, 14]);
        hdr[15..17].copy_from_slice(&[14, 10]);
        for field in hdr {
            buf.extend(field.to_le_bytes());
        }
        for (i, flags) in [0x400u32, 0x410, 0x424, 0x408, 0x418, 0, 0xc00].into_iter().enumerate() {
            for field in [24 + i as u32, 1, 0, 0, u32::MAX, flags] {
                buf.extend(field.to_le_bytes());
            }
        }
        buf.extend(17u32.to_le_bytes());
        buf.resize(12 + words as usize * 4, 0);
        buf.extend(0x0c5du32.to_le_bytes());
        buf.extend(10u32.to_le_bytes());
        buf.extend([0x12, 0x03, 0x94, 31]);
        buf.extend(b"x86_64-windows/include:aabcde23");
        buf.extend([0; 5]);
        buf
    }

    #[test]
    fn symbols_and_directives() {
        for version in [3, 4] {
            let data = sample(version).leak();
            assert_eq!(producer(data), Some(23));
            let (target, module) = read(data).unwrap();
            assert_eq!(target, b"x86_64-windows");
            assert_eq!(module.directives, b"/include:a");
            assert_eq!(module.symbols.len(), 5);
            let kinds = [
                Kind::Bitcode,
                Kind::WeakBitcode,
                Kind::Common(17),
                Kind::Undefined,
                Kind::Optional,
            ];
            for (i, sym) in module.symbols.iter().enumerate() {
                assert_eq!(sym.kind, kinds[i]);
                assert_eq!(sym.name, [b'a' + i as u8]);
            }
        }
    }

    #[test]
    fn bitcode_comdats() {
        // Give both a regular and a weak definition a COMDAT index.
        for version in [3, 4] {
            let mut data = sample(version);
            let first_symbol = 20 + 76;
            data[first_symbol + 16..first_symbol + 20].fill(0);
            data[first_symbol + 40..first_symbol + 44].fill(0);
            data[first_symbol + 20] |= 1 << 6; // FB_indirect
            let (_, module) = read(data.leak()).unwrap();
            assert_eq!(module.symbols[0].kind, Kind::ComdatBitcode { alias: true });
            assert_eq!(module.symbols[1].kind, Kind::ComdatBitcode { alias: false });
        }
    }

    #[test]
    fn invalid_tables() {
        assert!(read(sample(5).leak()).is_none());
        let data = sample(3).leak();
        for end in 0..data.len() {
            assert!(read(&data[..end]).is_none());
        }
        for offset in [8, 20 + 28, 20 + 32, 20 + 36, 20 + 40, 20 + 60, 20 + 76] {
            let mut buf = sample(3);
            buf[offset..offset + 4].fill(0xff);
            assert!(read(buf.leak()).is_none());
        }
    }
}
