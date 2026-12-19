//! A DW_FORM_loclistx or DW_FORM_rnglistx operand selects a slot in
//! an offset table. By changing the slots we can share identical lists
//! without renumbering indices in the DIEs.
use super::{Format, byte, read32, take, uleb};
use crate::arch::Target;
use crate::elf::*;
use rayon::prelude::*;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Location,
    Range,
}

// Read one non-terminating entry and return its expression, if any.
// Location lists attach an expression to each range. The two kinds
// share the range encodings, but DW_LLE_default_location shifts the
// last three opcodes by one. Base address entries have no expression.
pub(super) fn entry<'a>(p: &mut &'a [u8], width: usize, kind: Kind) -> Option<&'a [u8]> {
    let op = byte(p)? as u32;
    match (kind, op) {
        (_, DW_RLE_base_addressx) => {
            uleb(p)?;
            return Some(&[]);
        }
        (_, DW_RLE_startx_endx | DW_RLE_startx_length | DW_RLE_offset_pair) => {
            uleb(p)?;
            uleb(p)?;
        }
        (Kind::Location, 5) => {} // DW_LLE_default_location
        (Kind::Range, DW_RLE_base_address) | (Kind::Location, 6) => {
            take(p, width)?;
            return Some(&[]);
        }
        (Kind::Range, DW_RLE_start_end) | (Kind::Location, 7) => {
            take(p, 2 * width)?;
        }
        (Kind::Range, DW_RLE_start_length) | (Kind::Location, 8) => {
            take(p, width)?;
            uleb(p)?;
        }
        _ => return None,
    }
    if kind == Kind::Range {
        return Some(&[]);
    }
    let n = usize::try_from(uleb(p)?).ok()?;
    take(p, n)
}

#[derive(Default)]
pub(super) struct Refs {
    // Byte positions in the rewritten CU where we must patch the table
    // base and any references that bypass the offset table.
    base: Option<u32>,
    pub direct: Vec<u32>,
    // List slots referenced by surviving DIEs.
    pub indices: Vec<u32>,
}

impl Refs {
    fn offset_fields(&self) -> impl Iterator<Item = u32> {
        self.base.into_iter().chain(self.direct.iter().copied())
    }

    pub(super) fn set_base(&mut self, at: u32) -> Option<()> {
        self.base.replace(at).is_none().then_some(())
    }
}

// One contribution to .debug_loclists or .debug_rnglists. Several CUs
// can name the same offset table, so collect its users before packing.
#[derive(Default)]
struct Table<'a, 'b> {
    start: usize,
    fmt: Format,
    bytes: &'a mut [u8],
    users: Vec<&'b Refs>,
    direct: bool,
    new_start: usize,
}

// A slot can point into the preceding list. Walk to the terminator
// since the last byte of an operand can also be zero.
fn check_list(bytes: &[u8], width: usize, kind: Kind) -> Option<()> {
    let mut p = bytes.strip_suffix(&[0])?;
    while !p.is_empty() {
        entry(&mut p, width, kind)?;
    }
    Some(())
}

impl Table<'_, '_> {
    fn pack<E: Target>(&mut self, kind: Kind) -> Option<usize> {
        let fallback = Some(self.bytes.len());
        // A direct reference may even point into the middle of a list.
        // Move such contributions intact, preserving all relative offsets.
        if self.direct || self.users.is_empty() {
            return fallback;
        }
        let fmt = self.fmt;
        let table = &mut self.bytes[fmt.len_size()..];
        let Some(width) = super::address_size::<E>(table) else { return fallback };
        // The slot count is always four bytes, even in DWARF64.
        let n = read32::<E>(table, 4)? as usize;
        let stride = fmt.offset_size();
        // List offsets are relative to the first slot after the header.
        let buf = &mut table[8..];
        if n > buf.len() / stride {
            return None;
        }
        if n == 0 {
            return fallback;
        }
        // Several CUs can share this table. A slot is live if any
        // surviving DIE in any of those CUs still uses its index.
        let mut used = vec![false; n];
        for &i in self.users.iter().flat_map(|r| &r.indices) {
            *used.get_mut(i as usize)? = true;
        }
        // In the common case each slot owns the bytes up to the next
        // slot. Validate this before writing anything. Shared suffixes
        // or reordered lists can violate this assumption.
        let offset = |buf: &[u8], i| {
            if i == n { Some(buf.len()) } else { fmt.read::<E>(buf, stride * i) }
        };
        let mut start = offset(buf, 0)?;
        if start != n * stride {
            return fallback;
        }
        for (i, &live) in used.iter().enumerate() {
            let end = offset(buf, i + 1)?;
            if end <= start || end > buf.len() {
                return fallback;
            }
            if live && check_list(&buf[start..end], width, kind).is_none() {
                return fallback;
            }
            start = end;
        }

        // A handful of recent lists captures most duplicates without a
        // hash table. All unused slots can share one end-of-list marker.
        let mut recent = [0..0, 0..0, 0..0, 0..0];
        let mut next = 0;
        let mut empty = None;
        // Pack in slot order. Copying a list or reusing an earlier one
        // keeps the write position behind the next unread list.
        let mut pos = n * stride;
        for (i, live) in used.into_iter().enumerate() {
            let a = offset(buf, i)?;
            let b = offset(buf, i + 1)?;
            let dst = if !live {
                *empty.get_or_insert_with(|| {
                    let begin = pos;
                    buf[pos] = 0;
                    pos += 1;
                    begin
                })
            } else if let Some(r) = recent.iter().find(|r| buf[(*r).clone()] == buf[a..b]) {
                r.start
            } else {
                let begin = pos;
                buf.copy_within(a..b, pos);
                pos += b - a;
                recent[next % 4] = begin..pos;
                next += 1;
                begin
            };
            fmt.write::<E>(buf, stride * i, dst)?;
        }
        let size = fmt.len_size() + 8 + pos;
        fmt.set_length::<E>(self.bytes, size)?;
        Some(size)
    }
}

/// Packs each table in place and updates the section offsets in the
/// CUs. The returned ranges tell the output writer which bytes to copy.
pub(super) fn compact<'a, E: Target>(
    data: &mut [u8],
    prefix: usize,
    kind: Kind,
    users: impl Iterator<Item = (&'a mut [u8], &'a Refs, Format)>,
) -> Option<Vec<Range<usize>>> {
    let mut units: Vec<_> = users.collect();
    if data.len() == prefix || units.iter().all(|(_, r, _)| r.base.is_none()) {
        return Some(vec![]);
    }
    let len = data.len();
    let mut rest = data.get_mut(prefix..)?;
    let mut tables = vec![];
    while !rest.is_empty() {
        let start = len - rest.len();
        let (fmt, size) = super::contribution::<E>(rest, 8)?;
        let bytes = rest.split_off_mut(..size)?;
        tables.push(Table { start, fmt, bytes, ..Table::default() });
    }
    for (cu, r, fmt) in &units {
        if r.base.is_none() && !r.indices.is_empty() {
            return None;
        }
        for at in r.offset_fields() {
            let old = fmt.read::<E>(cu, at as usize)?;
            if old < prefix {
                continue;
            }
            let i = tables.partition_point(|t| t.start <= old) - 1;
            let table = &mut tables[i];
            if Some(at) == r.base {
                if table.fmt != *fmt || old != table.start + fmt.len_size() + 8 {
                    return None;
                }
                table.users.push(r);
            } else {
                if old >= len {
                    return None;
                }
                table.direct = true;
            }
        }
    }

    let sizes = tables.par_iter_mut().map(|t| t.pack::<E>(kind)).collect::<Option<Vec<_>>>()?;
    // Each worker used the beginning of its original slice. Assign final
    // section offsets now and let the output writer skip the unused tails.
    let mut ranges = Vec::with_capacity(tables.len() + 1);
    if prefix != 0 {
        ranges.push(0..prefix)
    }
    let mut next = prefix;
    for (table, size) in tables.iter_mut().zip(sizes) {
        table.new_start = next;
        ranges.push(table.start..table.start + size);
        next += size;
    }
    if next == len {
        return Some(vec![]);
    }
    // A base always follows the header, and a direct reference kept its
    // entire contribution intact. Both move by the contribution's delta.
    for (cu, r, fmt) in &mut units {
        for at in r.offset_fields() {
            let at = at as usize;
            let old = fmt.read::<E>(cu, at)?;
            if old < prefix {
                continue;
            }
            let t = &tables[tables.partition_point(|t| t.start <= old) - 1];
            let new = t.new_start + (old - t.start);
            fmt.write::<E>(cu, at, new)?;
        }
    }
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    fn table(index: &[u32], entries: &[u8]) -> Vec<u8> {
        let size = 8 + 4 * index.len() + entries.len();
        let mut data = (size as u32).to_le_bytes().to_vec();
        data.extend([5, 0, 8, 0]);
        data.extend((index.len() as u32).to_le_bytes());
        for i in index {
            data.extend(i.to_le_bytes());
        }
        data.extend(entries);
        data
    }

    #[test]
    fn shared_table_and_direct_offset() {
        // The first two CUs use the same table. Both live slots should
        // share one list, and both unused slots should share a terminator.
        let list = [5, 1, 0x50, 0]; // default_location, DW_OP_reg0
        let a = table(&[16, 20, 24, 28], &list.repeat(4));
        let b = table(&[8, 12], &list.repeat(2));
        let start = 1 + a.len() as u32;
        let mut data = [vec![42], a, b.clone()].concat();
        let mut x = 13u32.to_le_bytes();
        let mut y = x;
        // This CU refers to b by both index and offset. The table
        // must move intact and both offsets must follow it.
        let mut z = [(start + 12).to_le_bytes(), (start + 20).to_le_bytes()].concat();
        let first = Refs { base: Some(0), indices: vec![0], ..Refs::default() };
        let second = Refs { base: Some(0), indices: vec![2], ..Refs::default() };
        let third = Refs { base: Some(0), indices: vec![1], direct: vec![4] };
        let refs = [
            (x.as_mut_slice(), &first, Format::Dwarf32),
            (y.as_mut_slice(), &second, Format::Dwarf32),
            (z.as_mut_slice(), &third, Format::Dwarf32),
        ];
        let ranges = compact::<X86_64>(&mut data, 1, Kind::Location, refs.into_iter()).unwrap();
        let out: Vec<_> = ranges.iter().flat_map(|r| data[r.clone()].iter().copied()).collect();
        let new = table(&[16, 20, 16, 20], &[5, 1, 0x50, 0, 0]);
        let dest = 1 + new.len() as u32;
        assert_eq!(out, [vec![42], new, b].concat());
        assert_eq!(read32::<X86_64>(&x, 0), Some(13));
        assert_eq!(read32::<X86_64>(&z, 0), Some(dest + 12));
        assert_eq!(read32::<X86_64>(&z, 4), Some(dest + 20));
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn dwarf64_location_lists() {
        use super::super::expr;

        // Both lists contain a DW_OP_call_ref beyond 4 GiB, even
        // though the target's address size is only four bytes.
        let mut data = vec![0xff; 4];
        data.extend(48u64.to_le_bytes());
        data.extend([5, 0, 4, 0, 2, 0, 0, 0]);
        data.extend(16u64.to_le_bytes());
        data.extend(28u64.to_le_bytes());
        data.extend([5, 9, 0x9a, 42, 0, 0, 0, 1, 0, 0, 0, 0].repeat(2));

        let fmt = Format::Dwarf64;
        let refs = Refs { indices: vec![0, 1], ..Refs::default() };
        let mut t = Table { fmt, bytes: &mut data, ..Table::default() };
        t.users.push(&refs);
        let size = t.pack::<X86_64>(Kind::Location).unwrap();
        let out = &data[..size];
        assert_eq!(out.len(), 48);
        let start = expr::list_offset::<X86_64>(out, 20, 1, fmt).unwrap();
        let mut targets = vec![];
        expr::scan_list::<X86_64>(out, start, 4, fmt, |r| {
            targets.push((r.offset, r.value, r.size));
            Some(())
        })
        .unwrap();
        assert_eq!(targets, [(39, 0x1_0000_002a, 8)]);
    }

    #[test]
    fn preserve_shared_suffix() {
        // The second slot starts inside the first list, just after
        // the zero operand of base_addressx. Slot 0 needs both entries.
        let mut data = table(&[8, 10], &[1, 0, 4, 3, 4, 0]);
        let before = data.clone();
        let refs = Refs { indices: vec![0], ..Refs::default() };
        let mut t = Table { bytes: &mut data, ..Table::default() };
        t.users.push(&refs);
        assert_eq!(t.pack::<X86_64>(Kind::Range), Some(before.len()));
        assert_eq!(data, before);
    }
}
