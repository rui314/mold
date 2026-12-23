//! Type records for the TPI and IPI streams. Offsets here include both
//! the record length and leaf kind. Subrecords in a field list have only
//! a leaf kind and no length, so we have to walk their variable fields.

use mold_common::endian::{read_ul16, read_ul32};

use super::{hash_string_v1, jam_crc};

/// Smaller indices encode primitive types directly.
pub(super) const FIRST: u32 = 0x1000;

const LF_VTSHAPE: u16 = 0x000a;
const LF_LABEL: u16 = 0x000e;
pub(super) const LF_ENDPRECOMP: u16 = 0x0014;
const LF_MODIFIER: u16 = 0x1001;
const LF_POINTER: u16 = 0x1002;
const LF_PROCEDURE: u16 = 0x1008;
const LF_MFUNCTION: u16 = 0x1009;
const LF_BARRAY: u16 = 0x100b;
const LF_VFTPATH: u16 = 0x100d;
const LF_ARGLIST: u16 = 0x1201;
const LF_FIELDLIST: u16 = 0x1203;
const LF_DERIVED: u16 = 0x1204;
const LF_BITFIELD: u16 = 0x1205;
const LF_METHODLIST: u16 = 0x1206;
const LF_BCLASS: u16 = 0x1400;
const LF_VBCLASS: u16 = 0x1401;
const LF_IVBCLASS: u16 = 0x1402;
const LF_INDEX: u16 = 0x1404;
const LF_VFUNCTAB: u16 = 0x1409;
const LF_FRIENDCLS: u16 = 0x140a;
const LF_VFUNCOFF: u16 = 0x140c;
const LF_ENUMERATE: u16 = 0x1502;
const LF_ARRAY: u16 = 0x1503;
const LF_CLASS: u16 = 0x1504;
const LF_STRUCTURE: u16 = 0x1505;
const LF_UNION: u16 = 0x1506;
const LF_ENUM: u16 = 0x1507;
const LF_DIMARRAY: u16 = 0x1508;
pub(super) const LF_PRECOMP: u16 = 0x1509;
const LF_ALIAS: u16 = 0x150a;
const LF_DEFARG: u16 = 0x150b;
const LF_FRIENDFCN: u16 = 0x150c;
const LF_MEMBER: u16 = 0x150d;
const LF_STMEMBER: u16 = 0x150e;
const LF_METHOD: u16 = 0x150f;
const LF_NESTTYPE: u16 = 0x1510;
const LF_ONEMETHOD: u16 = 0x1511;
const LF_NESTTYPEEX: u16 = 0x1512;
const LF_MEMBERMODIFY: u16 = 0x1513;
pub(super) const LF_TYPESERVER2: u16 = 0x1515;
const LF_STRIDED_ARRAY: u16 = 0x1516;
const LF_MODIFIER_EX: u16 = 0x1518;
const LF_INTERFACE: u16 = 0x1519;
const LF_BINTERFACE: u16 = 0x151a;
const LF_VECTOR: u16 = 0x151b;
const LF_MATRIX: u16 = 0x151c;
const LF_VFTABLE: u16 = 0x151d;
pub(super) const LF_FUNC_ID: u16 = 0x1601;
pub(super) const LF_MFUNC_ID: u16 = 0x1602;
const LF_BUILDINFO: u16 = 0x1603;
const LF_SUBSTR_LIST: u16 = 0x1604;
const LF_STRING_ID: u16 = 0x1605;
const LF_UDT_SRC_LINE: u16 = 0x1606;
const LF_UDT_MOD_SRC_LINE: u16 = 0x1607;
const LF_CLASS2: u16 = 0x1608;
const LF_STRUCTURE2: u16 = 0x1609;
const LF_UNION2: u16 = 0x160a;
const LF_INTERFACE2: u16 = 0x160b;

pub(super) fn is_id(kind: u16) -> bool {
    (LF_FUNC_ID..=LF_UDT_MOD_SRC_LINE).contains(&kind)
}

/// Includes the leaf itself. Small nonnegative integers occupy a single
/// word, and larger or signed values have a tag followed by a payload.
pub(super) fn numeric_size(data: &[u8]) -> Option<usize> {
    let len = match read_ul16(data.get(..2)?) {
        0..=0x7fff => 0,
        0x8000 => 1,
        0x8001 | 0x8002 | 0x801c => 2,
        0x8003..=0x8005 => 4,
        0x800b => 6,
        0x8006 | 0x8009 | 0x800a | 0x800c | 0x801a => 8,
        0x8007 => 10,
        0x8008 | 0x800d | 0x8017..=0x8019 => 16,
        0x800e => 20,
        0x800f => 32,
        0x8010 => 2 + read_ul16(data.get(2..4)?) as usize, // LF_VARSTRING
        0x801b => 1 + memchr::memchr(0, data.get(2..)?)?,  // LF_UTF8STRING
        _ => return None,
    };
    (len + 2 <= data.len()).then_some(len + 2)
}

fn after_numeric(data: &[u8], pos: usize) -> Option<usize> {
    Some(pos + numeric_size(data.get(pos..)?)?)
}

fn cstring(data: &[u8], pos: usize) -> Option<&[u8]> {
    let rest = data.get(pos..)?;
    Some(&rest[..memchr::memchr(0, rest)?])
}

// An introducing virtual or pure introducing virtual method carries an
// extra 32-bit vtable offset following its type index.
fn method_size(attr: u16) -> usize {
    if matches!((attr >> 2) & 7, 4 | 6) { 12 } else { 8 }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Space {
    Type,
    Id,
}

fn patch(
    data: &mut [u8],
    at: usize,
    count: usize,
    space: Space,
    map: &mut impl FnMut(u32, Space) -> u32,
) -> Option<()> {
    let slots = data.get_mut(at..)?.get_mut(..count.checked_mul(4)?)?;
    for slot in slots.as_chunks_mut::<4>().0 {
        let index = read_ul32(slot);
        if index >= FIRST {
            *slot = map(index, space).to_le_bytes();
        }
    }
    Some(())
}

pub(super) enum Remap {
    Complete,
    Unknown(u16),
}

fn fields(mut data: &mut [u8], map: &mut impl FnMut(u32, Space) -> u32) -> Option<Remap> {
    while !data.is_empty() {
        let leaf = read_ul16(data.get(..2)?);
        let (mut size, named) = match leaf {
            LF_ENUMERATE => (after_numeric(data, 4)?, true),
            LF_VBCLASS | LF_IVBCLASS => {
                patch(data, 4, 2, Space::Type, map)?;
                (after_numeric(data, after_numeric(data, 12)?)?, false)
            }
            _ => {
                let field = match leaf {
                    LF_BCLASS | LF_BINTERFACE => (after_numeric(data, 8)?, false),
                    LF_INDEX | LF_VFUNCTAB | LF_FRIENDCLS => (8, false),
                    LF_VFUNCOFF => (12, false),
                    LF_MEMBER => (after_numeric(data, 8)?, true),
                    LF_ONEMETHOD => (method_size(read_ul16(data.get(2..4)?)), true),
                    LF_FRIENDFCN | LF_STMEMBER | LF_METHOD | LF_NESTTYPE | LF_NESTTYPEEX
                    | LF_MEMBERMODIFY => (8, true),
                    // Fields have no length prefix. Leave the rest of
                    // the list intact if we cannot find the next field.
                    _ => return Some(Remap::Unknown(leaf)),
                };
                patch(data, 4, 1, Space::Type, map)?;
                field
            }
        };
        if named {
            size += cstring(data, size)?.len() + 1;
        }
        // Both the subrecords and their enclosing LF_FIELDLIST are
        // padded to a 4-byte boundary.
        data = data.get_mut(size.next_multiple_of(4)..)?;
    }
    Some(Remap::Complete)
}

/// Replace references in a single aligned record. Type servers have
/// separate type and ID spaces. Object files number all records together.
/// Leave unknown records intact. Only malformed records return None.
pub(super) fn remap(data: &mut [u8], mut map: impl FnMut(u32, Space) -> u32) -> Option<Remap> {
    use Space::*;
    let leaf = read_ul16(data.get(2..4)?);
    match leaf {
        LF_LABEL | LF_VTSHAPE => {}
        LF_POINTER => {
            let attr = read_ul32(data.get(8..12)?);
            patch(data, 4, 1, Type, &mut map)?;
            // Pointer to a data or function member, or based on a type.
            if matches!((attr >> 5) & 7, 2 | 3) || attr & 31 == 8 {
                patch(data, 12, 1, Type, &mut map)?;
            }
        }
        LF_FUNC_ID | LF_UDT_SRC_LINE => {
            let (a, b) = if leaf == LF_FUNC_ID { (Id, Type) } else { (Type, Id) };
            patch(data, 4, 1, a, &mut map)?;
            patch(data, 8, 1, b, &mut map)?;
        }
        LF_STRING_ID => patch(data, 4, 1, Id, &mut map)?,
        LF_SUBSTR_LIST | LF_ARGLIST | LF_DERIVED | LF_VFTPATH => {
            let count = read_ul32(data.get(4..8)?) as usize;
            let space = if leaf == LF_SUBSTR_LIST { Id } else { Type };
            patch(data, 8, count, space, &mut map)?;
        }
        LF_BUILDINFO => {
            let count = read_ul16(data.get(4..6)?) as usize;
            patch(data, 6, count, Id, &mut map)?;
        }
        LF_PROCEDURE => {
            patch(data, 4, 1, Type, &mut map)?;
            patch(data, 12, 1, Type, &mut map)?;
        }
        LF_MFUNCTION => {
            patch(data, 4, 3, Type, &mut map)?;
            patch(data, 20, 1, Type, &mut map)?;
        }
        LF_CLASS | LF_STRUCTURE | LF_INTERFACE | LF_CLASS2 | LF_STRUCTURE2 | LF_INTERFACE2 => {
            patch(data, 8, 3, Type, &mut map)?;
        }
        LF_UNION | LF_UNION2 => patch(data, 8, 1, Type, &mut map)?,
        LF_ENUM => patch(data, 8, 2, Type, &mut map)?,
        LF_ARRAY | LF_DIMARRAY | LF_STRIDED_ARRAY | LF_VFTABLE | LF_MFUNC_ID => {
            patch(data, 4, 2, Type, &mut map)?;
        }
        LF_MODIFIER | LF_MODIFIER_EX | LF_BARRAY | LF_BITFIELD | LF_ALIAS | LF_DEFARG
        | LF_VECTOR | LF_MATRIX | LF_UDT_MOD_SRC_LINE => patch(data, 4, 1, Type, &mut map)?,
        LF_FIELDLIST => return fields(&mut data[4..], &mut map),
        LF_METHODLIST => {
            let mut methods = &mut data[4..];
            while !methods.is_empty() {
                patch(methods, 4, 1, Type, &mut map)?;
                let size = method_size(read_ul16(methods));
                methods = methods.get_mut(size..)?;
            }
        }
        _ => return Some(Remap::Unknown(leaf)),
    }
    Some(Remap::Complete)
}

/// Named type definitions and source lines are looked up by name and
/// by type index, respectively. Other records use the PDB's CRC variant.
pub(super) fn hash(data: &[u8]) -> Option<u32> {
    const FORWARD_REF: u16 = 0x80;
    const SCOPED: u16 = 0x100;
    const UNIQUE: u16 = 0x200;
    let kind = read_ul16(data.get(2..4)?);
    let pos = match kind {
        LF_UDT_SRC_LINE | LF_UDT_MOD_SRC_LINE => return Some(hash_string_v1(data.get(4..8)?)),
        LF_CLASS | LF_STRUCTURE | LF_INTERFACE => after_numeric(data, 20)?,
        LF_UNION => after_numeric(data, 12)?,
        LF_ENUM => 16,
        LF_CLASS2 | LF_STRUCTURE2 | LF_INTERFACE2 => after_numeric(data, after_numeric(data, 20)?)?,
        LF_UNION2 => after_numeric(data, after_numeric(data, 12)?)?,
        _ => return Some(jam_crc(data)),
    };
    let properties = if kind >= LF_CLASS2 { 4 } else { 6 };
    let flags = read_ul16(data.get(properties..properties + 2)?);
    let name = cstring(data, pos)?;
    let unique =
        if flags & UNIQUE != 0 { Some(cstring(data, pos + name.len() + 1)?) } else { None };
    let anonymous = unique.is_some()
        && (name == b"<unnamed-tag>"
            || name == b"__unnamed"
            || name.ends_with(b"::<unnamed-tag>")
            || name.ends_with(b"::__unnamed"));
    if flags & FORWARD_REF != 0 || anonymous {
        return Some(jam_crc(data));
    }
    if flags & SCOPED == 0 {
        return Some(hash_string_v1(name));
    }
    Some(unique.map_or_else(|| jam_crc(data), hash_string_v1))
}
