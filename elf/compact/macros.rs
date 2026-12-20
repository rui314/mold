//! GCC with -g3 emits a .debug_macro unit per header. Different objects
//! often contain identical copies once relocations have been applied.
//! Share those copies and patch both DW_MACRO_import and the CU's
//! DW_AT_GNU_macros or DW_AT_macros to refer to the retained units.

use super::{Format, Section, byte, lookup, take, uleb};
use crate::arch::Target;

pub(super) fn compact<E: Target>(
    sec: &mut Section,
    line: &[(usize, usize)],
) -> Option<Vec<(usize, usize)>> {
    let mut p = sec.data.get(sec.prefix..)?;
    let mut offsets = vec![];
    let mut imports = vec![];
    let mut lines = vec![];
    let mut next = sec.prefix;
    if sec.prefix != 0 {
        sec.ranges.push(0..sec.prefix);
    }
    let mut shared = hashbrown::HashMap::new();
    while !p.is_empty() {
        let unit = p;
        let old = sec.data.len() - p.len();
        if !matches!(E::read_u16(take(&mut p, 2)?), 4 | 5) {
            return None;
        }
        // We know the standard opcodes, but not custom operand tables.
        let flags = byte(&mut p)?;
        if flags & !3 != 0 {
            return None;
        }
        let fmt = if flags & 1 == 0 { Format::Dwarf32 } else { Format::Dwarf64 };
        let n = fmt.offset_size();
        if flags & 2 != 0 {
            lines.push((sec.data.len() - p.len(), fmt));
            take(&mut p, n)?;
        }
        // A macro unit has no length field. Read to the zero opcode.
        loop {
            match byte(&mut p)? {
                0 => break,
                1 | 2 => {
                    // define, undef
                    uleb(&mut p)?;
                    p = &p[memchr::memchr(0, p)? + 1..];
                }
                3 | 11 | 12 => {
                    // start_file, define_strx, undef_strx
                    uleb(&mut p)?;
                    uleb(&mut p)?;
                }
                4 => {} // end_file
                5 | 6 | 8 | 9 => {
                    // define/undef with a string offset
                    uleb(&mut p)?;
                    take(&mut p, n)?;
                }
                7 => {
                    // import
                    imports.push((sec.data.len() - p.len(), fmt));
                    take(&mut p, n)?;
                }
                10 => {
                    // import_sup
                    take(&mut p, n)?;
                }
                _ => return None,
            }
        }
        let bytes = &unit[..unit.len() - p.len()];
        let dest = *shared.entry(bytes).or_insert(next);
        offsets.push((old, dest));
        if dest == next {
            sec.ranges.push(old..old + bytes.len());
            next += bytes.len();
        }
    }

    // Imports can point forward. Wait until we have the entire offset
    // map and no longer need the original bytes as keys.
    drop(shared);
    for (fixups, map) in [(lines, line), (imports, &offsets[..])] {
        for (at, fmt) in fixups {
            let old = fmt.read::<E>(&sec.data, at)?;
            fmt.write::<E>(&mut sec.data, at, lookup(map, old)?)?;
        }
    }
    Some(offsets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::X86_64;

    #[test]
    fn shared_macro_unit() {
        let header = [4, 0, 0, 5, 1, 2, 0, 0, 0, 0]; // define_strp
        let mut s = Section::default();
        s.data.extend(header);
        s.data.extend(header);
        s.data.extend([4, 0, 2, 20, 0, 0, 0, 7, 10, 0, 0, 0, 0]);
        let offsets = compact::<X86_64>(&mut s, &[(20, 15)]).unwrap();
        assert_eq!(offsets, [(0, 0), (10, 0), (20, 10)]);
        assert_eq!(s.ranges, [0..10, 20..33]);
        assert_eq!(&s.data[20..], &[4, 0, 2, 15, 0, 0, 0, 7, 0, 0, 0, 0, 0]);
    }
}
