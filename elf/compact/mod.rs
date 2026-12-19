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
mod lists;
mod output;
mod prefix;
mod ranges;

use crate::arch::Target;
use crate::chunks::OutputSectionId;
use crate::context::Context;
use mold_common::leb128::encode_uleb as write_uleb;
use std::ops::Range;

pub(crate) use prefix::prepare;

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
    aranges: Section,
    rnglists: Section,
    loclists: Section,
    str_offsets: Section,
    addr: Section,
}

impl Sections {
    fn entries(&mut self) -> [(&'static str, &mut Section); 8] {
        [
            (".debug_info", &mut self.info),
            (".debug_abbrev", &mut self.abbrev),
            (".debug_line", &mut self.line),
            (".debug_aranges", &mut self.aranges),
            (".debug_rnglists", &mut self.rnglists),
            (".debug_loclists", &mut self.loclists),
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
    let info = info::compact::<E>(sec)?;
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

// Section offsets can exceed 4 GiB. Keep CU-relative DIE offsets and
// the per-CU index narrow, even for DWARF64.
fn unit_size<E: Target>(data: &[u8]) -> Option<(Format, usize)> {
    let (fmt, size) = contribution::<E>(data, 0)?;
    let body = &data[fmt.len_size()..size];
    (size <= u32::MAX as usize
        && body.len() >= 5 + fmt.offset_size()
        && E::read_u16(body) == 5
        && body[2] == crate::elf::DW_UT_compile as u8
        && matches!(body[3], 4 | 8))
    .then_some((fmt, size))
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
    fn unsupported_form_aborts_compaction() {
        let mut s = Sections {
            info: section(unit(&[1, 0])),
            abbrev: section(vec![1, 0x11, 1, 3, 0x7e, 0, 0, 0]),
            ..Sections::default()
        };
        assert!(compact::<X86_64>(&mut s).is_none());
    }
}
