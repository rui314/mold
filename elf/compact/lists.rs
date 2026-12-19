use super::{byte, take, uleb};
use crate::elf::*;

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
