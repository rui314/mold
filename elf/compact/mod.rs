//! Optional post-relocation DWARF compaction. Partition the input before
//! relocation so offsets in the untouched prefix remain valid. All edits
//! are made to scratch buffers, committed together only on success.
#![allow(non_upper_case_globals)]

mod abbrev;
mod expr;
mod index;
mod info;
mod lists;
mod output;
mod prefix;

use crate::arch::Target;
use crate::chunks::OutputSectionId;
use mold_common::leb128::encode_uleb as write_uleb;
use std::ops::Range;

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
