//! Optional DWARF compaction. Before relocation, `prepare` puts the
//! debug sections we cannot rewrite first. Their offsets will stay
//! valid as we shrink the rest of each section.
//!
//! Once symbol addresses are final, `run` applies relocations to scratch
//! buffers. We can then read the DWARF just as a debugger would, with
//! references between sections already resolved. We install all the
//! rewritten sections together because they refer to one another.
//! If any step fails, the original chunks can still write the output.
#![allow(non_upper_case_globals)]

mod abbrev;
mod expr;
mod index;
mod info;
mod line;
mod lists;
mod macros;
mod output;
mod prefix;
mod ranges;
mod scopes;
mod strings;

use crate::arch::Target;
use crate::chunks::{ChunkHeader, OutputSectionId};
use crate::context::Context;
use crate::elf::{SHT_MIPS_DWARF, SHT_PROGBITS};
use mold_common::leb128::encode_uleb as write_uleb;
use std::ops::Range;

pub(crate) use prefix::prepare;

fn is_dwarf_section<E: Target>(hdr: &ChunkHeader<E>) -> bool {
    let ty = hdr.shdr.sh_type.get();
    !hdr.is_alloc() && (ty == SHT_PROGBITS || E::IS_MIPS && ty == SHT_MIPS_DWARF)
}

// DW_AT_addr_base belongs to the CU. DIEs, range lists and location
// lists all use the same address table.
#[derive(Default)]
struct AddressTable {
    base: Option<usize>,
    // Map old indices to new ones. An empty map means identity.
    map: Vec<u32>,
}

impl AddressTable {
    // A zero address marks discarded code. Index zero is a valid
    // reference to the first slot, so test the address in that slot.
    fn is_dead(&self, data: &[u8], index: u64, width: usize) -> Option<bool> {
        let offset = self.base?.checked_add(usize::try_from(index).ok()?.checked_mul(width)?)?;
        Some(data.get(offset..)?.get(..width)?.iter().all(|b| *b == 0))
    }
}

// Scratch space for one debug section. output::load writes the relocated
// bytes here. If the debug sections shrink overall, output::install moves
// data and ranges into a CompactedSection.
#[derive(Default)]
struct Section {
    // compute_section_headers keeps Output chunks but can move them.
    id: Option<OutputSectionId>,
    // The bytes before this offset must stay in place.
    prefix: usize,
    data: Vec<u8>,
    // An empty list means the entire buffer, as in CompactedSection.
    ranges: Vec<Range<usize>>,
}

impl Section {
    fn size(&self) -> usize {
        if self.ranges.is_empty() {
            self.data.len()
        } else {
            self.ranges.iter().map(Range::len).sum()
        }
    }
}

// Keep the relocated sections together so the DIE reader can look up
// abbreviations in .debug_abbrev as it walks .debug_info.
#[derive(Default)]
pub(crate) struct Sections {
    info: Section,
    abbrev: Section,
    line: Section,
    macros: Section,
    aranges: Section,
    ranges: Section,
    rnglists: Section,
    loclists: Section,
    loc: Section,
    str_offsets: Section,
    addr: Section,
    string_size: usize,
}

impl Sections {
    fn entries(&mut self) -> [(&'static str, &mut Section); 11] {
        [
            (".debug_info", &mut self.info),
            (".debug_abbrev", &mut self.abbrev),
            (".debug_line", &mut self.line),
            (".debug_macro", &mut self.macros),
            (".debug_aranges", &mut self.aranges),
            (".debug_ranges", &mut self.ranges),
            (".debug_rnglists", &mut self.rnglists),
            (".debug_loclists", &mut self.loclists),
            (".debug_loc", &mut self.loc),
            (".debug_str_offsets", &mut self.str_offsets),
            (".debug_addr", &mut self.addr),
        ]
    }
}

/// Installs the rewritten sections only if their combined size shrinks.
/// Returns the old and new offsets of each rewritten CU in `.debug_info`,
/// followed by the old and new sizes of the section.
pub(crate) fn run<E: Target>(
    ctx: &mut Context<E>,
    sections: &mut Sections,
) -> Option<Vec<(usize, usize)>> {
    let _t = ctx.timer("compact_debug");
    let load = ctx.timer("relocate_debug_sections");
    let before = output::load(ctx, sections)?;
    drop(load);
    let rewrite = ctx.timer("rewrite_debug_sections");
    let offsets = compact::<E>(sections)?;
    drop(rewrite);
    let after = sections.entries().iter().map(|(_, s)| s.size()).sum::<usize>();
    if after >= before {
        return None;
    }
    output::install(ctx, sections);
    Some(offsets)
}

fn compact<E: Target>(sec: &mut Sections) -> Option<Vec<(usize, usize)>> {
    let line = line::compact::<E>(&mut sec.line)?;
    let macros = macros::compact::<E>(&mut sec.macros, &line)?;
    let info = info::compact::<E>(sec, &line, &macros)?;
    ranges::aranges::<E>(&mut sec.aranges.data, sec.aranges.prefix, &info)?;
    Some(info)
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    data.split_off(..n)
}

fn byte(data: &mut &[u8]) -> Option<u8> {
    data.split_off_first().copied()
}

fn read32<E: Target>(data: &[u8], offset: usize) -> Option<u32> {
    Some(E::read_u32(data.get(offset..)?.get(..4)?))
}

// The DWARF 5 line, address and list tables start with a version,
// address size and segment selector size after the initial length.
fn address_size<E: Target>(body: &[u8]) -> Option<usize> {
    let [_, _, width @ (4 | 8), 0] = body.get(..4)? else { return None };
    (E::read_u16(body) == 5).then_some(*width as usize)
}

// A contribution's format controls its section offsets and initial
// length, independently of the target's address size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Format {
    #[default]
    Dwarf32,
    Dwarf64,
}

impl Format {
    fn len_size(self) -> usize {
        match self {
            Self::Dwarf32 => 4,
            Self::Dwarf64 => 12,
        }
    }

    fn offset_size(self) -> usize {
        match self {
            Self::Dwarf32 => 4,
            Self::Dwarf64 => 8,
        }
    }

    fn read<E: Target>(self, data: &[u8], at: usize) -> Option<usize> {
        match self {
            Self::Dwarf32 => Some(read32::<E>(data, at)? as usize),
            Self::Dwarf64 => usize::try_from(E::read_u64(data.get(at..)?.get(..8)?)).ok(),
        }
    }

    fn write<E: Target>(self, data: &mut [u8], at: usize, value: usize) -> Option<()> {
        let dst = data.get_mut(at..)?.get_mut(..self.offset_size())?;
        match self {
            Self::Dwarf32 => E::write_u32(dst, u32::try_from(value).ok()?),
            Self::Dwarf64 => E::write_u64(dst, value as u64),
        }
        Some(())
    }

    fn set_length<E: Target>(self, data: &mut [u8], total: usize) -> Option<()> {
        let len = total.checked_sub(self.len_size())?;
        match self {
            Self::Dwarf32 if len >= 0xfffffff0 => None,
            Self::Dwarf32 => self.write::<E>(data, 0, len),
            Self::Dwarf64 => {
                data.get_mut(..4)?.fill(0xff);
                self.write::<E>(data, 4, len)
            }
        }
    }
}

// The length excludes the initial length field itself. Values in the
// reserved range are invalid except for the DWARF64 escape.
fn contribution<E: Target>(data: &[u8], min: usize) -> Option<(Format, usize)> {
    let (fmt, len) = match read32::<E>(data, 0)? {
        u32::MAX => (Format::Dwarf64, Format::Dwarf64.read::<E>(data, 4)?),
        0xfffffff0.. => return None,
        n => (Format::Dwarf32, n as usize),
    };
    let size = fmt.len_size().checked_add(len)?;
    (len >= min && size <= data.len()).then_some((fmt, size))
}

// DWARF 4 puts the address size after the abbreviation offset.
// DWARF 5 moves it before the offset and adds a unit type.
#[derive(Clone, Copy, Default)]
struct Header {
    fmt: Format,
    version: u16,
    addr_size: usize,
}

impl Header {
    fn abbrev_pos(self) -> usize {
        self.fmt.len_size() + if self.version == 4 { 2 } else { 4 }
    }

    fn size(self) -> usize {
        self.fmt.len_size() + self.fmt.offset_size() + if self.version == 4 { 3 } else { 4 }
    }
}

// Section offsets can exceed 4 GiB. Keep CU-relative DIE offsets and
// the per-CU index narrow, even for DWARF64.
fn unit_header<E: Target>(data: &[u8]) -> Option<(Header, usize)> {
    let (fmt, size) = contribution::<E>(data, 2)?;
    let body = &data[fmt.len_size()..size];
    let version = E::read_u16(body);
    let addr_size = match version {
        4 => *body.get(2 + fmt.offset_size())?,
        5 if *body.get(2)? == crate::elf::DW_UT_compile as u8 => *body.get(3)?,
        _ => return None,
    };
    let h = Header { fmt, version, addr_size: addr_size as usize };
    (size <= u32::MAX as usize && size > h.size() && matches!(addr_size, 4 | 8))
        .then_some((h, size))
}

// Offsets in the fixed prefix stay unchanged. Everywhere else we
// require an exact match. An offset inside a unit can move by a
// different amount than the unit itself.
fn lookup(offsets: &[(usize, usize)], old: usize) -> Option<usize> {
    match offsets.binary_search_by_key(&old, |x| x.0) {
        Ok(i) => Some(offsets[i].1),
        Err(0) => Some(old),
        Err(_) => None,
    }
}

// A malformed or unsupported input must allow the ordinary linker to
// emit its original contents. In particular, do not unwrap a short read.
#[inline]
fn uleb(data: &mut &[u8]) -> Option<u64> {
    let first = byte(data)?;
    if first < 128 {
        return Some(first as u64);
    }
    let mut n = (first & 127) as u64;
    for shift in (7..64).step_by(7) {
        let b = byte(data)?;
        if shift == 63 && b > 1 {
            return None;
        }
        n |= ((b & 127) as u64) << shift;
        if b < 128 {
            return Some(n);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    fn section(data: Vec<u8>) -> Section {
        Section { data, ..Section::default() }
    }

    fn unit(dies: &[u8]) -> Vec<u8> {
        let mut data = ((9 + dies.len()) as u32).to_le_bytes().to_vec();
        data.extend([5, 0, 1, 8, 0, 0, 0, 0]); // version, unit type, address size, abbreviations
        data.extend(dies);
        data.push(0);
        data
    }

    #[test]
    fn shared_string_table_and_growing_references() {
        // Both CUs use the same table. Index 128 becomes a two-byte
        // ULEB before str_offsets_base. This pushes the target of the
        // forward ref1 over the ULEB boundary, from 127 to 129.
        let mut dies = vec![1, 128, 8, 0, 0, 0, 2, 127];
        dies.extend([b'x'; 106]);
        dies.push(0);
        assert_eq!(12 + dies.len(), 127);
        for i in 0..128 {
            dies.extend([3, i]);
        }
        dies.extend([4, 127, 0, 0, 0]);
        let mut offsets = (4u32 + 4 * 132).to_le_bytes().to_vec();
        offsets.extend([5, 0, 0, 0]);
        for i in 0..132u32 {
            offsets.extend(i.min(128).to_le_bytes());
        }
        let mut s = Sections {
            info: section(unit(&dies).repeat(2)),
            abbrev: section(vec![
                1, 0x11, 1, 3, 0x25, 0x72, 0x17, 0, 0, // CU: name (strx1), str_offsets_base
                2, 0x16, 0, 0x49, 0x11, 3, 8, 0, 0, // typedef: type (ref1), name (string)
                3, 0x24, 0, 3, 0x25, 0, 0, // base_type: name (strx1)
                4, 0x0f, 0, 0x49, 0x13, 0, 0, // pointer_type: type (ref4)
                0,
            ]),
            str_offsets: section(offsets),
            string_size: 129,
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(s.str_offsets.data.len(), 8 + 129 * 4);
        assert_eq!(read32::<X86_64>(&s.str_offsets.data, 8 + 128 * 4), Some(128));
        assert_eq!(s.info.ranges.len(), 2);
        for r in &s.info.ranges {
            let data = &s.info.data[r.clone()];
            assert_eq!(&data[12..22], &[1, 0x80, 1, 8, 0, 0, 0, 2, 0x81, 1]);
            assert_eq!(&data[129..131], &[3, 0]);
            assert_eq!(&data[data.len() - 4..], &[4, 0x81, 1, 0]);
        }
    }

    #[test]
    fn dwarf4_range_lists() {
        // Entry at 24 is used twice. The reference to 48 starts a
        // shared suffix, so we cannot merge [0, 20) with [20, 30).
        let pairs = |v: &[(u32, u32)]| -> Vec<u8> {
            v.iter()
                .flat_map(|&(a, b)| a.to_le_bytes().into_iter().chain(b.to_le_bytes()))
                .collect()
        };
        let max = u32::MAX;
        let mut s = Sections {
            info: section(vec![
                28, 0, 0, 0, 4, 0, 0, 0, 0, 0, 4, // DWARF 4 CU header
                1, 24, 0, 0, 0, // CU ranges
                2, 48, 0, 0, 0, // start_scope at the shared suffix
                2, 24, 0, 0, 0, // same list as the CU
                2, 104, 0, 0, 0, 0, // empty list, then end of CU
            ]),
            abbrev: section(vec![
                1, 0x11, 1, 0x55, 0x17, 0, 0, // compile_unit: ranges
                2, 0x34, 0, 0x2c, 0x17, 0, 0, 0, // variable: start_scope
            ]),
            ranges: section(pairs(&[
                (0, 0), // fixed prefix
                (100, 110),
                (0, 0), // unreferenced list
                (1, 1),
                (0, 10),
                (10, 20),
                (20, 30),
                (30, 30),
                (30, 40),
                (max, 40),
                (40, 50),
                (max, max),
                (0, 0),
                (1, 1),
                (0, 0), // empty list
            ])),
            ..Sections::default()
        };
        s.ranges.prefix = 8;
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(
            s.ranges.data,
            pairs(&[(0, 0), (0, 20), (20, 40), (max, 40), (40, 50), (max, max), (0, 0), (0, 0)])
        );
        for (at, offset) in [(12, 8), (17, 16), (22, 8), (27, 56)] {
            assert_eq!(read32::<X86_64>(&s.info.data, at), Some(offset));
        }
    }

    #[test]
    fn dwarf4_location_and_string_references() {
        // Both CUs use the same input abbreviations. Only the DWARF 5
        // CU can use a shared string table. In the DWARF 4 CU, shrinking
        // ref4 moves the type used by DW_OP_GNU_convert from 21 to 18.
        let mut info = vec![
            23, 0, 0, 0, 4, 0, 0, 0, 0, 0, 4, // DWARF 4 CU header
            1, 2, 0, 0, 0, 0, 21, 0, 0, 0, // variable: location, type
            3, 1, 0, 0, 0, 0, // base_type: name, end of children
        ];
        let mut dies = vec![1];
        dies.extend([3, 0, 0, 0, 0].repeat(5));
        info.extend(unit(&dies));
        let mut s = Sections {
            info: section(info),
            abbrev: section(vec![
                1, 0x11, 1, 0, 0, // compile_unit
                2, 0x34, 0, 2, 0x17, 0x49, 0x13, 0, 0, // variable: location, type
                3, 0x24, 0, 3, 0x0e, 0, 0, 0, // base_type: name (strp)
            ]),
            loc: section(vec![
                0xff, 0xff, 0xff, 0xff, 0, 16, 0, 0, // base address
                0, 0, 0, 0, 8, 0, 0, 0, 3, 0, 0x31, 0xf7, 21, // [0, 8), lit1, GNU_convert
                0, 0, 0, 0, 0, 0, 0, 0, // end of list
            ]),
            string_size: 2,
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(&s.loc.data[18..21], &[0x31, 0xf7, 18]);
        assert_eq!(&s.info.data[17..24], &[18, 3, 1, 0, 0, 0, 0]);
        assert_eq!(s.str_offsets.data.len(), 12); // Only string 0 was indexed.
    }

    #[test]
    fn sample_only_dwarf5_strings() {
        // Sampling 32 of all 33 CUs would miss the middle one, the only
        // CU that can use strx. Its most frequent string is at offset 2.
        let v4 = [9, 0, 0, 0, 4, 0, 0, 0, 0, 0, 8, 1, 0].repeat(16);
        let mut dies = vec![1, 2, 0, 0, 0, 0];
        dies.extend([2, 2, 0, 0, 0].repeat(6));
        let mut s = Sections {
            info: section([v4.clone(), unit(&dies), v4].concat()),
            abbrev: section(vec![
                1, 0x11, 1, 0, 0, // compile_unit
                2, 0x24, 0, 3, 0x0e, 0, 0, 0, // base_type: name (strp)
            ]),
            string_size: 4,
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(read32::<X86_64>(&s.str_offsets.data, 8), Some(2));
    }

    #[test]
    fn expression_reference_must_fit_its_original_width() {
        // Inserting str_offsets_base moves the base type by four bytes.
        // DW_OP_convert cannot grow without changing the expression.
        for target in [123, 127] {
            let mut dies = vec![1, 2, 3, 0x31, 0xa8, target];
            dies.resize(target as usize - 12 - 1, b'x');
            dies.push(0);
            dies.extend([3, 0, 0, 0, 0].repeat(5));
            let mut s = Sections {
                info: section(unit(&dies)),
                abbrev: section(vec![
                    1, 0x11, 1, 0, 0, // compile_unit
                    2, 0x34, 0, 2, 0x18, 3, 8, 0, 0, // variable: location, name
                    3, 0x24, 0, 3, 0x0e, 0, 0, // base_type: name (strp)
                    0,
                ]),
                string_size: 2,
                ..Sections::default()
            };
            let result = compact::<X86_64>(&mut s);
            if target == 123 {
                result.unwrap();
                assert_eq!(&s.info.data[19..22], &[0x31, 0xa8, 127]);
            } else {
                assert!(result.is_none());
            }
        }
    }

    #[test]
    fn preserve_indices_used_by_macros() {
        let offsets = vec![12, 0, 0, 0, 5, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0];
        let mut s = Sections {
            // GNU_macros with a data4 operand must not become a skip.
            abbrev: section(vec![1, 0x11, 1, 0x72, 0x17, 0x99, 0x42, 6, 3, 0x26, 0, 0, 0]),
            info: section(unit(&[1, 8, 0, 0, 0, 0, 0, 0, 0, 1, 0])),
            str_offsets: section(offsets.clone()),
            string_size: 8,
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(s.str_offsets.data, offsets);
    }

    #[test]
    fn frequent_abbreviation_uses_one_byte() {
        // Code 128 is the most frequent one. Codes 1 and 2 tie for second.
        let mut abbrev = vec![1, 0x11, 1, 0, 0];
        for code in 2..=127 {
            abbrev.extend([code, 0x3b, 0, 0, 0]);
        }
        abbrev.extend([0x80, 1, 0x0d, 0, 0x32, 0x0b, 0, 0, 0]);
        let mut s = Sections {
            info: section(unit(&[1, 2, 0x80, 1, 3, 0x80, 1, 2, 0x80, 1, 1])),
            abbrev: section(abbrev),
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(s.info.data[s.info.ranges[0].clone()], unit(&[2, 3, 1, 3, 1, 2, 1, 1]));
        assert_eq!(&s.abbrev.data[..7], &[1, 0x0d, 0, 0x32, 0x0b, 0, 0]);
    }

    #[test]
    fn big_endian_three_byte_indices() {
        // Both indices are three bytes wide on input. Folding duplicate
        // entries turns strx3(1) into strx(0) and addrx3(2) into addrx3(1).
        let mut s = Sections {
            info: section(vec![
                0, 0, 0, 25, 0, 5, 1, 4, 0, 0, 0, 0, // DWARF32 CU header
                1, 0, 0, 0, 8, 0, 0, 0, 8, // str_offsets_base, addr_base
                2, 0, 0, 1, 0, 0, 2, 0, // name, low_pc, end of children
            ]),
            abbrev: section(vec![
                1, 0x11, 1, 0x72, 0x17, 0x73, 0x17, 0, 0, // compile_unit
                2, 0x2e, 0, 3, 0x27, 0x11, 0x2b, 0, 0, 0, // subprogram
            ]),
            str_offsets: section(vec![0, 0, 0, 12, 0, 5, 0, 0, 0, 0, 1, 2, 0, 0, 1, 2]),
            string_size: 0x103,
            addr: section(vec![
                0, 0, 0, 16, 0, 5, 4, 0, // three addresses
                0, 0, 0x10, 0, 0, 0, 0x10, 0, 0, 0, 0x20, 0,
            ]),
            ..Sections::default()
        };
        compact::<crate::arch::S390x>(&mut s).unwrap();
        let data = &s.info.data[s.info.ranges[0].clone()];
        assert_eq!(&data[..4], &[0, 0, 0, 23]);
        assert_eq!(&data[21..], &[2, 0, 0, 0, 1, 0]);
        assert_eq!(s.str_offsets.data, [0, 0, 0, 8, 0, 5, 0, 0, 0, 0, 1, 2]);
    }

    #[test]
    fn remap_address_tables_and_preserve_expression_indices() {
        fn addresses(values: &[u64]) -> Vec<u8> {
            let mut table = (4 + 8 * values.len() as u32).to_le_bytes().to_vec();
            table.extend([5, 0, 8, 0]);
            for &value in values {
                table.extend(value.to_le_bytes());
            }
            table
        }

        // DW_OP_addrx in the expression pins indices 0 and 1. The
        // remaining duplicates can be folded. The DIE, range list and
        // location list must all use index 2 for address 0x1000.
        let first = unit(&[
            1, 8, 0, 0, 0, 12, 0, 0, 0, 12, 0, 0, 0, 0, // CU
            2, 2, 0xa1, 1, 5, // subprogram
            4, 0, // variable
        ]);
        let second = unit(&[3, 72, 0, 0, 0, 1]);
        let tail = addresses(&[0x2000, 0x3000]);
        let mut s = Sections {
            abbrev: section(vec![
                1, 0x11, 1, 0x73, 0x17, 0x74, 0x17, // addr_base, rnglists_base
                0x8c, 1, 0x17, 0x55, 0x23, 0, 0, // loclists_base, ranges
                2, 0x2e, 0, 0x40, 0x18, 0x52, 0x29, 0, 0, // frame_base, entry_pc (addrx1)
                3, 0x11, 1, 0xb3, 0x42, 0x17, 0x11, 0x1b, 0,
                0, // GNU_addr_base, low_pc (addrx)
                4, 0x34, 0, 2, 0x22, 0, 0, // variable: location (loclistx)
                0,
            ]),
            info: section([first, second].concat()),
            addr: section(
                [addresses(&[0, 0, 0, 0, 0x1000, 0x1000, 0x1007]), tail.clone()].concat(),
            ),
            rnglists: section(vec![16, 0, 0, 0, 5, 0, 8, 0, 1, 0, 0, 0, 4, 0, 0, 0, 3, 5, 7, 0]),
            loclists: section(vec![
                18, 0, 0, 0, 5, 0, 8, 0, 1, 0, 0, 0, 4, 0, 0, 0, // header and one offset
                2, 5, 6, 1, 0x50, 0, // DW_LLE_startx_endx, DW_OP_reg0
            ]),
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        assert_eq!(s.addr.data, [addresses(&[0, 0, 0x1000, 0x1007]), tail].concat());
        assert_eq!(&s.rnglists.data[16..], &[3, 2, 7, 0]);
        assert_eq!(&s.loclists.data[16..], &[2, 2, 3, 1, 0x50, 0]);
        assert_eq!(&s.info.data[s.info.ranges[0].clone()][26..], &[2, 2, 0xa1, 1, 2, 4, 0, 0]);
        assert_eq!(&s.info.data[s.info.ranges[1].clone()], unit(&[3, 48, 0, 0, 0, 1]));
    }

    #[test]
    fn cross_unit_reference_protects_only_its_target() {
        let mut s = Sections::default();
        s.abbrev.data = vec![
            1, 0x11, 1, 0, 0, // compile_unit
            2, 0x2e, 0, 0x11, 1, 0x12, 6, 0, 0, // subprogram: low_pc, high_pc
            3, 0x2e, 0, 0x31, 0x10, 0, 0, // subprogram: abstract_origin (ref_addr)
            0,
        ];
        let mut first = unit(&[1, 3, 0, 0, 0, 0]);
        let mut second = vec![1];
        for _ in 0..2 {
            second.push(2);
            second.extend(0u64.to_le_bytes());
            second.extend(18u32.to_le_bytes());
        }
        // Only the second of two discarded functions is needed by the first CU.
        let target = first.len() as u32 + 26;
        first[14..18].copy_from_slice(&target.to_le_bytes());
        s.info.data = [first, unit(&second)].concat();
        let offsets = compact::<X86_64>(&mut s).unwrap();
        let result: Vec<_> =
            s.info.ranges.iter().flat_map(|r| s.info.data[r.clone()].iter().copied()).collect();
        let new = offsets[1].1 + 13;
        assert_eq!(read32::<X86_64>(&result, 14), Some(new as u32));
        assert_eq!(&result[new..], &[2, 0, 0, 0, 0, 0, 0, 0, 0, 18, 0]);
    }

    #[test]
    fn unsupported_form_aborts_compaction() {
        let mut s = Sections {
            info: section(unit(&[1, 0])),
            abbrev: section(vec![1, 0x11, 1, 3, 0x7e, 0, 0, 0]),
            ..Sections::default()
        };
        assert!(compact::<X86_64>(&mut s).is_none());
    }

    fn check_scopes(input: &[u8], expected: &[u8]) {
        // The first child starts at offset 17. Address index 0 denotes
        // discarded code, index 1 denotes live code.
        let cu = |children: &[u8]| unit(&[&[1, 8, 0, 0, 0][..], children].concat());
        let mut addr = vec![20, 0, 0, 0, 5, 0, 8, 0];
        addr.extend(0u64.to_le_bytes());
        addr.extend(0x1000u64.to_le_bytes());
        let mut s = Sections {
            info: section(cu(input)),
            addr: section(addr),
            abbrev: section(vec![
                1, 0x11, 1, 0x73, 0x17, 0, 0, // compile_unit: addr_base
                2, 0x2e, 1, 0x11, 0x29, 0x12, 0x0b, 0, 0, // subprogram: low_pc, high_pc
                3, 0x05, 0, 0, 0, // formal_parameter
                4, 0x05, 0, 0x31, 0x11, 0, 0, // formal_parameter: abstract_origin (ref1)
                5, 0x0b, 1, 0, 0, // lexical_block
                6, 0x1d, 0, 0, 0, // inlined_subroutine
                7, 0x48, 0, 0, 0, // call_site
                8, 0x34, 0, 2, 0x18, 0, 0, // variable: location (exprloc)
                9, 0x1d, 1, 0x52, 1, 0, 0, // inline: entry_pc (addr)
                10, 0x1d, 0, 0x52, 0x29, 0, 0, // inline: entry_pc (addrx1)
                11, 0x2e, 0, 0x11, 0x29, 0x12, 0x0b, 0x52, 1, 0, 0, // function with entry_pc
                0,
            ]),
            ..Sections::default()
        };
        compact::<X86_64>(&mut s).unwrap();
        let result: Vec<_> =
            s.info.ranges.iter().flat_map(|r| s.info.data[r.clone()].iter().copied()).collect();
        assert_eq!(result, cu(expected));
    }

    #[test]
    fn only_reachable_scope_cycles_survive() {
        let mut dies = vec![
            2, 0, 1, 3, 4, 31, 5, 6, 0, 7, 0, // A refers to B's parameter
            2, 0, 1, 3, 4, 20, 6, 0, // B refers to A's parameter
            2, 0, 1, 3, 0, // unrelated C
        ];
        check_scopes(&dies, &[]);

        // A live function refers to A's parameter. Keep both A and B,
        // dropping their unused scopes and moving B's parameter to 27.
        dies.extend([2, 1, 1, 4, 20, 0]);
        check_scopes(&dies, &[2, 0, 1, 3, 4, 27, 0, 2, 0, 1, 3, 4, 20, 0, 2, 1, 1, 4, 20, 0]);
    }

    #[test]
    fn static_local_keeps_only_enclosing_scopes() {
        // The variable's DW_OP_addrx keeps its block but not the inline
        // scope inside the block or the call site outside it.
        check_scopes(&[2, 0, 1, 5, 8, 2, 0xa1, 1, 6, 0, 7, 0], &[2, 0, 1, 5, 8, 2, 0xa1, 1, 0, 0]);
    }

    #[test]
    fn inline_entry_pc_in_discarded_function() {
        let mut child = vec![2, 0, 1, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        check_scopes(&child, &[]);
        child[4] = 17;
        check_scopes(&child, &child); // nonzero entry
        child[4] = 0;
        child.extend([4, 20]);
        check_scopes(&child, &child); // incoming reference to the inline
        child.truncate(12);
        child.extend([8, 2, 0xa1, 1, 0, 0]);
        check_scopes(&child, &child); // static local
        let indexed = [2, 0, 1, 10, 0, 0];
        check_scopes(&indexed, &indexed);
        let function = [11, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        check_scopes(&function, &function);
    }

    #[test]
    fn live_nested_function_keeps_its_own_scopes() {
        check_scopes(
            &[2, 0, 1, 5, 6, 0, 2, 1, 1, 5, 6, 0, 7, 0, 7, 0],
            &[2, 0, 1, 2, 1, 1, 5, 6, 0, 7, 0, 0],
        );
    }
}
