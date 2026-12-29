//! A variable can carry a DWARF expression in its DIE or use a location
//! list to supply different expressions for different PC ranges. Both
//! can refer to other DIEs, for example the type used by DW_OP_convert.
//!
//! Walk the bytecode just far enough to find those operands. Patching
//! them at their original width preserves branch displacements and the
//! lengths of nested expressions.

#![allow(non_upper_case_globals)]

use super::{Format, byte, read32, take, uleb};
use crate::arch::Target;
use crate::elf::{
    DW_FORM_block, DW_FORM_block1, DW_FORM_block2, DW_FORM_block4, DW_FORM_exprloc,
    DW_FORM_loclistx, DW_FORM_sec_offset,
};

/// A DIE reference to patch once the target's new offset is known.
/// `offset` locates the operand in the buffer being scanned. `value`
/// locates the target relative to the CU, or to the start of
/// `.debug_info` if `absolute` is set. `size` is the number of bytes
/// available for the replacement, even for a ULEB128 operand.
#[derive(Clone, Copy, Debug)]
pub(super) struct Reference {
    pub offset: usize,
    pub value: usize,
    pub size: u8,
    pub absolute: bool,
    pub leb: bool,
}

// DW_AT_location, string_length, return_addr, data_member_location,
// frame_base, segment, static_link, use_location and vtable_elem_location.
fn is_location_attr(attr: u32) -> bool {
    matches!(attr, 0x02 | 0x19 | 0x2a | 0x38 | 0x40 | 0x46 | 0x48 | 0x4a | 0x4d)
}

// For DW_FORM_sec_offset, the attribute tells us whether the offset
// points into a location list section.
pub(super) fn is_list(attr: u32, form: u32) -> bool {
    form == DW_FORM_loclistx || (form == DW_FORM_sec_offset && is_location_attr(attr))
}

pub(super) fn is_expr(attr: u32, form: u32) -> bool {
    match form {
        DW_FORM_exprloc => true,
        // Some producers use blocks for expressions. Other blocks, such as
        // DW_AT_const_value, contain arbitrary bytes.
        DW_FORM_block | DW_FORM_block1 | DW_FORM_block2 | DW_FORM_block4 => {
            is_location_attr(attr)
                || matches!(attr, 0x0b..=0x0d | 0x22 | 0x2e | 0x2f | 0x37 | 0x4e..=0x51 | 0x71)
                || matches!(attr, 0x7e | 0x83..=0x86 | 0x2111..=0x2114)
        }
        _ => false,
    }
}

// DW_AT_loclists_base points at the first offset slot. Read the header
// just before it to check the index, then add the selected offset to
// the same base to find the list in .debug_loclists.
pub(super) fn list_offset<E: Target>(
    data: &[u8],
    base: usize,
    index: usize,
    fmt: Format,
) -> Option<usize> {
    let unit = data.get(base.checked_sub(fmt.len_size() + 8)?..)?;
    let (format, size) = super::contribution::<E>(unit, 8)?;
    let table = &unit[format.len_size()..size];
    if format != fmt || super::address_size::<E>(table).is_none() {
        return None;
    }
    let count = read32::<E>(table, 4)? as usize;
    let slots = &table[8..];
    let width = fmt.offset_size();
    if count <= index || slots.len() / width < count {
        return None;
    }
    let rel = fmt.read::<E>(slots, width * index)?;
    (width * count..slots.len()).contains(&rel).then(|| base + rel)
}

// Signed and unsigned operands have the same continuation bit.
fn skip_leb(data: &mut &[u8]) -> Option<()> {
    for _ in 0..10 {
        if byte(data)? < 128 {
            return Some(());
        }
    }
    None
}

/// Calls `visit` for each DIE reference. Returns true if the expression
/// may describe storage that outlives the function, such as a static
/// local. An unknown opcode stops the scan since we cannot tell where
/// the next instruction begins.
pub(super) fn scan<E: Target>(
    data: &[u8],
    addr_size: usize,
    fmt: Format,
    last_addr: &mut u64,
    mut visit: impl FnMut(Reference) -> Option<()>,
) -> Option<bool> {
    scan_expr::<E>(data, data.len(), addr_size, fmt, 0, last_addr, &mut visit)
}

// end is measured from the start of the caller's buffer. Subtracting
// p.len() gives the operand position even inside DW_OP_entry_value.
fn scan_expr<E: Target>(
    mut p: &[u8],
    end: usize,
    addr_size: usize,
    fmt: Format,
    depth: u8,
    last_addr: &mut u64,
    visit: &mut dyn FnMut(Reference) -> Option<()>,
) -> Option<bool> {
    if depth > 32 {
        return None;
    }
    let mut storage = false;
    let len = p.len();
    while !p.is_empty() {
        let first = p.len() == len;
        let op = byte(&mut p)?;
        match op {
            // No operands, including lit0..31 and reg0..31.
            0x06 | 0x12..=0x14 | 0x16..=0x22 | 0x24..=0x27 | 0x29..=0x2e | 0x30..=0x6f => {}
            0x96 | 0x97 | 0x9c | 0x9f | 0xf0 => {}
            0x9b | 0xe0 => storage = true, // form_tls_address, GNU_push_tls_address
            0x03 => {
                storage = true; // addr
                take(&mut p, addr_size)?;
            }
            0xa1 | 0xa2 | 0xfb | 0xfc => {
                storage = true; // addrx, constx and GNU variants
                // Address indices in expressions keep their original
                // encoding. Protect the table through the highest one.
                *last_addr = (*last_addr).max(uleb(&mut p)?);
            }
            // Constants, stack indices, branch deltas and dereference sizes.
            0x08 | 0x09 | 0x15 | 0x94 | 0x95 => p = p.get(1..)?,
            0x0a | 0x0b | 0x28 | 0x2f => p = p.get(2..)?,
            0x0c | 0x0d => p = p.get(4..)?,
            0x0e | 0x0f => p = p.get(8..)?,
            0x10 | 0x11 | 0x23 | 0x70..=0x91 | 0x93 => skip_leb(&mut p)?,
            0x92 | 0x9d => {
                skip_leb(&mut p)?;
                skip_leb(&mut p)?;
            }
            // implicit_value is literal data. Only entry_value nests an expression.
            0x9e | 0xa3 | 0xf3 => {
                let size = usize::try_from(uleb(&mut p)?).ok()?;
                let block = take(&mut p, size)?;
                if op != 0x9e {
                    storage |= scan_expr::<E>(
                        block,
                        end - p.len(),
                        addr_size,
                        fmt,
                        depth + 1,
                        last_addr,
                        visit,
                    )?;
                }
            }
            // call2, call4 and GNU_parameter_ref have fixed-width CU offsets.
            // call_ref and implicit_pointer use the DWARF section offset size.
            0x98..=0x9a | 0xa0 | 0xf2 | 0xfa => {
                storage |= op != 0xfa;
                let offset = end - p.len();
                let absolute = matches!(op, 0x9a | 0xa0 | 0xf2);
                let (value, size) = if absolute {
                    let n = fmt.offset_size();
                    (fmt.read::<E>(take(&mut p, n)?, 0)?, n as u8)
                } else if op == 0x98 {
                    (E::read_u16(take(&mut p, 2)?) as usize, 2)
                } else {
                    (read32::<E>(take(&mut p, 4)?, 0)? as usize, 4)
                };
                visit(Reference { offset, value, size, absolute, leb: false })?;
                if matches!(op, 0xa0 | 0xf2) {
                    skip_leb(&mut p)?;
                }
            }
            // Typed operations carry a CU-relative ULEB128 type reference.
            0xa4..=0xa9 | 0xf4..=0xf7 | 0xf9 => {
                match op {
                    0xa5 | 0xf5 => skip_leb(&mut p)?,      // register number
                    0xa6 | 0xa7 | 0xf6 => p = p.get(1..)?, // dereference size
                    _ => {}
                }
                let before = p.len();
                let offset = end - before;
                let value = u32::try_from(uleb(&mut p)?).ok()? as usize;
                // convert and reinterpret use zero for the generic type.
                if value == 0 && matches!(op, 0xa8 | 0xa9 | 0xf7 | 0xf9) {
                    continue;
                }
                let size = (before - p.len()) as u8;
                visit(Reference { offset, value, size, absolute: false, leb: true })?;
                if matches!(op, 0xa4 | 0xf4) {
                    let n = byte(&mut p)? as usize;
                    take(&mut p, n)?;
                }
            }
            _ => return None,
        }
        // A lone constant denotes an address. A constant followed by
        // DW_OP_stack_value denotes the value itself.
        storage |= first && p.is_empty() && matches!(op, 0x08..=0x11 | 0x30..=0x4f);
    }
    Some(storage)
}

/// Scans the expressions in one location list. Each reference's offset
/// is relative to the start of .debug_loc or .debug_loclists.
pub(super) fn scan_list<E: Target>(
    data: &[u8],
    offset: usize,
    header: super::Header,
    last_addr: &mut u64,
    mut visit: impl FnMut(Reference) -> Option<()>,
) -> Option<bool> {
    let mut p = data.get(offset..)?;
    let mut storage = false;
    let width = header.addr_size;
    loop {
        let expr = if header.version == 4 {
            // Only two zeros end a .debug_loc list. A single zero can
            // be a base-relative offset. mold uses 1 for tombstones.
            let pair = take(&mut p, 2 * width)?;
            if pair.iter().all(|&b| b == 0) {
                break;
            }
            if pair[..width].iter().all(|&b| b == 0xff) {
                continue; // Base address selection entry.
            }
            let size = E::read_u16(take(&mut p, 2)?) as usize;
            take(&mut p, size)?
        } else {
            if *p.first()? == 0 {
                break;
            }
            super::lists::entry(&mut p, width, super::lists::Kind::Location)?
        };
        if !expr.is_empty() {
            let end = data.len() - p.len();
            storage |= scan_expr::<E>(expr, end, width, header.fmt, 0, last_addr, &mut visit)?;
        }
    }
    Some(storage)
}
