//! Compact address range tables after the linker has replaced references
//! to discarded code with zero.

#![allow(non_upper_case_globals)]

use super::{Format, contribution, take};
use crate::arch::Target;

// Each contribution has its own format, so a section can mix DWARF32
// and DWARF64. Pass the original section offset to the writer. Once it
// has appended the new contribution we can fill in its length.
pub(super) fn rewrite<E: Target>(
    data: &mut Vec<u8>,
    prefix: usize,
    mut write: impl FnMut(&[u8], usize, Format, &mut Vec<u8>) -> Option<()>,
) -> Option<()> {
    if prefix == data.len() {
        return Some(());
    }
    let mut input = data.get(prefix..)?;
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..prefix]);
    while !input.is_empty() {
        let old = data.len() - input.len();
        let (fmt, size) = contribution::<E>(input, 0)?;
        let start = out.len();
        write(take(&mut input, size)?, old, fmt, &mut out)?;
        let size = out.len() - start;
        fmt.set_length::<E>(&mut out[start..], size)?;
    }
    *data = out;
    Some(())
}

// Each .debug_aranges header points to a CU in .debug_info. Update
// that offset even if all the (address, length) pairs survive.
pub(super) fn aranges<E: Target>(
    data: &mut Vec<u8>,
    prefix: usize,
    info: &[(usize, usize)],
) -> Option<()> {
    rewrite::<E>(data, prefix, |unit, _, fmt, out| {
        let version = fmt.len_size();
        let addr = version + 2 + fmt.offset_size();
        let [n @ (4 | 8), 0] = unit.get(addr..addr + 2)? else { return None };
        let width = *n as usize;
        // The first tuple is aligned to twice the address size.
        let header = (addr + 2).next_multiple_of(2 * width);
        let zero = &[0; 16][..2 * width];
        let rows = unit.get(header..)?.strip_suffix(zero)?;
        if E::read_u16(&unit[version..]) != 2 || !rows.len().is_multiple_of(2 * width) {
            return None;
        }
        let cu = super::lookup(info, fmt.read::<E>(unit, version + 2)?)?;
        let start = out.len();
        out.extend_from_slice(&unit[..header]);
        fmt.write::<E>(out, start + version + 2, cu)?;
        for row in rows.chunks_exact(2 * width) {
            // An early (0, 0) also looks like a terminator. Removing it
            // could make some readers see previously hidden tuples.
            if row[..width] != zero[..width] || row == zero {
                out.extend_from_slice(row);
            }
        }
        out.extend_from_slice(zero);
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::aranges;
    use crate::arch::X86_64;

    fn set(cu: u32, rows: &[[u32; 2]]) -> Vec<u8> {
        let mut v = ((20 + 8 * rows.len()) as u32).to_le_bytes().to_vec();
        v.extend([2, 0]);
        v.extend(cu.to_le_bytes());
        v.extend([4, 0, 1, 2, 3, 4]);
        for x in rows.iter().flatten() {
            v.extend(x.to_le_bytes());
        }
        v.extend([0; 8]);
        v
    }

    #[test]
    fn keep_aranges_padding_and_terminators() {
        let prefix = set(12, &[[0, 1]]);
        let a = set(4, &[[0, 2]]);
        let b = set(24, &[[0, 0], [0, 3], [16, 4]]);
        let mut data = [prefix.as_slice(), &a, &b].concat();
        aranges::<X86_64>(&mut data, prefix.len(), &[(12, 12), (24, 20)]).unwrap();
        assert_eq!(data, [prefix, set(4, &[]), set(20, &[[0, 0], [16, 4]])].concat());
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn aranges_above_4gib() {
        let old = (1usize << 32) + 16;
        let new = old - 8;
        let mut data = vec![0xff; 4];
        data.extend(52u64.to_le_bytes());
        data.extend([2, 0]);
        data.extend(old.to_le_bytes());
        data.extend([8, 0]);
        data.extend([0; 8]); // The first tuple starts at offset 32.
        data.extend(0u64.to_le_bytes());
        data.extend(8u64.to_le_bytes());
        data.extend([0; 16]);
        aranges::<X86_64>(&mut data, 0, &[(old, new)]).unwrap();
        assert_eq!(data.len(), 48);
        assert_eq!(data[4..12], 36u64.to_le_bytes());
        assert_eq!(data[14..22], new.to_le_bytes());
    }
}
