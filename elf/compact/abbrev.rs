//! Each DIE starts with a code that selects a declaration in .debug_abbrev.
//! The declaration gives the tag and the order and encoding of the
//! attributes. Only the operands follow the code in .debug_info.
//!
//! Many DIEs share a declaration. Decide once which operands need decoding
//! and how to write them. For example, a one-byte file number and a
//! two-byte line number followed by a type reference need just two
//! operations, `Skip(3)` and `Attr` for `DW_AT_type`.
use super::{Format, byte, expr, take, uleb, write_uleb};
use crate::arch::Target;
use crate::elf::*;
use mold_common::leb128::uleb_size;
use std::cmp::Reverse;
use std::ops::Range;

pub(super) const DW_AT_sibling: u32 = 0x01;
pub(super) const DW_AT_stmt_list: u32 = 0x10;
pub(super) const DW_AT_const_value: u32 = 0x1c;
pub(super) const DW_AT_start_scope: u32 = 0x2c;
pub(super) const DW_AT_entry_pc: u32 = 0x52;
pub(super) const DW_AT_macros: u32 = 0x79;
pub(super) const DW_AT_loclists_base: u32 = 0x8c;
pub(super) const DW_AT_GNU_macros: u32 = 0x2119;
pub(super) const DW_AT_GNU_addr_base: u32 = 0x2133;
pub(super) const DW_AT_GNU_locviews: u32 = 0x2137;
pub(super) const DW_TAG_subprogram: u32 = 0x2e;
pub(super) const DW_TAG_variable: u32 = 0x34;

pub(super) enum Op {
    // Advance by this many bytes when scanning. Copy them verbatim
    // when rewriting.
    Skip(usize),
    // Decode one operand to inspect its value or find its end.
    Attr(Attribute),
}

// Read the operand but omit it from the rewritten DIE.
pub(super) const OMIT: u32 = 0;

pub(super) struct Attribute {
    pub name: u32,
    // Always decode the input using its original form.
    pub form: u32,
    pub output: u32,
    // Byte offset of the output form in Table::bytes. For example, if
    // one DW_AT_high_pc would grow, the scan can restore the original
    // form here for every DIE that uses this declaration.
    pub pos: u32,
}

// Both passes use the same operations, first to scan the input DIEs
// and then to rewrite them.
#[derive(Default)]
pub(super) struct Decl {
    pub tag: u32,
    pub children: bool,
    pub ops: Vec<Op>,
    // Encoded declaration without the abbreviation code or terminating zeros.
    body: Range<usize>,
    pub count: u32,
    pub code: u32,
}

#[derive(Default)]
pub(super) struct Table {
    // Indexed by the abbreviation code in the input DIE.
    pub decls: Vec<Decl>,
    // Encoded output declarations. Build these alongside the operations
    // so we only have to parse .debug_abbrev once per CU.
    pub bytes: Vec<u8>,
}

impl Table {
    pub fn parse(mut p: &[u8], addr_size: usize, fmt: Format, len: usize) -> Option<Self> {
        // Abbreviation codes start at one. Reserve slot zero for the
        // null DIE that terminates a list of children.
        let mut decls = vec![Decl::default()];
        let mut bytes = Vec::new();
        loop {
            let code = uleb(&mut p)?;
            if code == 0 {
                break;
            }
            // Dense codes let the inner loop index the table directly.
            if code != decls.len() as u64 {
                return None;
            }
            let start = bytes.len();
            let tag = u32::try_from(uleb(&mut p)?).ok()?;
            let children = byte(&mut p)?;
            write_uleb(&mut bytes, tag as u64);
            bytes.push(children);
            let mut ops: Vec<Op> = Vec::new();
            loop {
                let name = u32::try_from(uleb(&mut p)?).ok()?;
                let form = u32::try_from(uleb(&mut p)?).ok()?;
                if name == 0 && form == 0 {
                    break;
                }
                let output = output_form(name, form, tag, len)?;
                let mut pos = 0;
                if output != OMIT {
                    write_uleb(&mut bytes, name as u64);
                    pos = u32::try_from(bytes.len()).ok()?;
                    write_uleb(&mut bytes, output as u64);
                }
                // The signed constant is part of the declaration. Each
                // DIE using it consumes zero bytes for this attribute.
                if form == DW_FORM_implicit_const {
                    let start = p;
                    while byte(&mut p)? & 128 != 0 {}
                    bytes.extend_from_slice(&start[..start.len() - p.len()]);
                }
                if let Some(n) = width(form, addr_size, fmt)
                    && output == form
                    && can_skip(name, form)
                {
                    match (n, ops.last_mut()) {
                        (0, _) => {}
                        (_, Some(Op::Skip(bytes))) => *bytes = bytes.checked_add(n)?,
                        _ => ops.push(Op::Skip(n)),
                    }
                } else {
                    ops.push(Op::Attr(Attribute { name, form, output, pos }));
                }
            }
            decls.push(Decl {
                tag,
                children: children != 0,
                ops,
                body: start..bytes.len(),
                count: 0,
                code: 0,
            });
        }
        Some(Self { decls, bytes })
    }

    // Code zero is reserved, leaving 127 one-byte codes. Give them to
    // the most frequent declarations and keep decls indexed by the
    // original codes so we can still read the input DIEs.
    // Return an upper bound on expansion from codes that became longer.
    pub fn recode(&mut self, insert_base: Option<usize>, strings: bool) -> usize {
        let mut order: Vec<_> = (1..self.decls.len()).collect();
        if order.len() >= 128 {
            order.sort_unstable_by_key(|&i| (Reverse(self.decls[i].count), i));
        }

        let mut bytes = Vec::with_capacity(self.bytes.len());
        let mut growth = 0;
        for (i, old) in order.into_iter().enumerate() {
            let d = &mut self.decls[old];
            let new = (i + 1) as u64;
            d.code = new as u32;
            // Count only growth. A shorter code later in the CU cannot
            // reduce the offset of an earlier reference target.
            growth += d.count as usize * uleb_size(new).saturating_sub(uleb_size(old as u64));
            // The shared table can assign a string a larger index than
            // the original fixed-width form can hold. Use ULEB128.
            if strings {
                for op in &mut d.ops {
                    let Op::Attr(attr) = op else { continue };
                    if attr.output != OMIT
                        && ((attr.form == DW_FORM_strp && d.tag != DW_TAG_compile_unit)
                            || matches!(attr.form, DW_FORM_strx | DW_FORM_strx1..=DW_FORM_strx4))
                    {
                        attr.output = DW_FORM_strx;
                        self.bytes[attr.pos as usize] = attr.output as u8;
                    }
                }
            }

            write_uleb(&mut bytes, new);
            bytes.extend_from_slice(&self.bytes[d.body.clone()]);
            // The writer appends the matching base to the root DIE.
            if insert_base == Some(old) {
                bytes.extend([DW_AT_str_offsets_base as u8, DW_FORM_sec_offset as u8]);
            }
            bytes.extend([0, 0]);
        }
        bytes.push(0);
        self.bytes = bytes;
        growth
    }
}

// Choose an initial encoding before seeing the DIEs. An attribute
// marked OMIT still consumes its input operand. None means we cannot
// safely rewrite this declaration.
fn output_form(name: u32, form: u32, tag: u32, len: usize) -> Option<u32> {
    match (name, form) {
        (0, _) | (_, 0) => None,
        (DW_AT_sibling, f) if !(DW_FORM_ref_addr..=DW_FORM_ref_udata).contains(&f) => None,
        // A reader can find the next sibling by walking the children.
        // Keep the shortcut for namespaces, which can have many children.
        (DW_AT_sibling, _) if tag != DW_TAG_namespace => Some(OMIT),
        (DW_AT_addr_base | DW_AT_GNU_addr_base | DW_AT_str_offsets_base | DW_AT_stmt_list, f) => {
            (f == DW_FORM_sec_offset).then_some(f)
        }
        (DW_AT_macros | DW_AT_GNU_macros, f) => {
            matches!(f, DW_FORM_sec_offset | DW_FORM_data4 | DW_FORM_data8).then_some(f)
        }
        // Four ULEB bytes hold 28 bits. Even if the CU grows to five
        // times its input size, every ref4 we convert must still fit
        // in its original four bytes.
        (_, DW_FORM_ref4) if len < (1 << 28) / 5 => Some(DW_FORM_ref_udata),
        (_, DW_FORM_ref1 | DW_FORM_ref2 | DW_FORM_ref8) => Some(DW_FORM_ref_udata),
        (DW_AT_high_pc, DW_FORM_data4 | DW_FORM_data8) => Some(DW_FORM_udata),
        _ => Some(form),
    }
}

// A fixed width alone does not make an operand safe to skip. A
// reference can change value even if its form stays the same.
fn can_skip(name: u32, form: u32) -> bool {
    !matches!(
        (name, form),
        (DW_AT_low_pc | DW_AT_entry_pc | DW_AT_high_pc | DW_AT_const_value, _)
        | (DW_AT_ranges | DW_AT_macros | DW_AT_GNU_macros, _)
        | (_, DW_FORM_ref_addr..=DW_FORM_ref8 | DW_FORM_strp | DW_FORM_sec_offset)
        | (_, DW_FORM_strx1..=DW_FORM_strx4 | DW_FORM_addrx1..=DW_FORM_addrx4)
    )
}

// Some(0) means the declaration supplies the entire value. None
// covers variable-length forms and forms we cannot decode.
fn width(form: u32, addr_size: usize, fmt: Format) -> Option<usize> {
    Some(match form {
        DW_FORM_flag_present | DW_FORM_implicit_const => 0,
        DW_FORM_data1 | DW_FORM_flag | DW_FORM_ref1 | DW_FORM_addrx1 | DW_FORM_strx1 => 1,
        DW_FORM_data2 | DW_FORM_ref2 | DW_FORM_addrx2 | DW_FORM_strx2 => 2,
        DW_FORM_addrx3 | DW_FORM_strx3 => 3,
        DW_FORM_data4 | DW_FORM_ref4 | DW_FORM_addrx4 | DW_FORM_strx4 | DW_FORM_ref_sup4 => 4,
        DW_FORM_ref_addr | DW_FORM_strp | DW_FORM_line_strp | DW_FORM_sec_offset
        | DW_FORM_strp_sup => fmt.offset_size(),
        DW_FORM_data8 | DW_FORM_ref8 | DW_FORM_ref_sig8 | DW_FORM_ref_sup8 => 8,
        DW_FORM_data16 => 16,
        DW_FORM_addr => addr_size,
        _ => return None,
    })
}

impl Attribute {
    // Consume one input operand. Return a scalar for values we inspect,
    // or the bytecode for expressions that can contain DIE references.
    // For other operands the caller only needs to know how far p advanced.
    #[inline]
    pub fn read<'a, E: Target>(
        &self,
        p: &mut &'a [u8],
        addr_size: usize,
        fmt: Format,
    ) -> Option<(u64, &'a [u8])> {
        let n = match self.form {
            DW_FORM_string => {
                let n = memchr::memchr(0, p)?;
                take(p, n + 1)?;
                0
            }
            DW_FORM_udata | DW_FORM_addrx | DW_FORM_strx | DW_FORM_ref_udata | DW_FORM_rnglistx
            | DW_FORM_loclistx => uleb(p)?,
            DW_FORM_sdata => {
                while byte(p)? & 128 != 0 {}
                0
            }
            DW_FORM_block | DW_FORM_exprloc | DW_FORM_block1 | DW_FORM_block2 | DW_FORM_block4 => {
                let size = match self.form {
                    DW_FORM_block1 => byte(p)? as usize,
                    DW_FORM_block2 => E::read_u16(take(p, 2)?) as usize,
                    DW_FORM_block4 => E::read_u32(take(p, 4)?) as usize,
                    _ => usize::try_from(uleb(p)?).ok()?,
                };
                let data = take(p, size)?;
                if expr::is_expr(self.name, self.form) {
                    return Some((0, data));
                }
                0
            }
            _ => match take(p, width(self.form, addr_size, fmt)?)? {
                [] => 0,
                &[x] => x as u64,
                x if x.len() == 2 => E::read_u16(x) as u64,
                &[x, y, z] if E::IS_LITTLE => u32::from_le_bytes([x, y, z, 0]) as u64,
                &[x, y, z] => u32::from_be_bytes([0, x, y, z]) as u64,
                x if x.len() == 4 => E::read_u32(x) as u64,
                x if x.len() == 8 => E::read_u64(x),
                _ => 0,
            },
        };
        Some((n, &[]))
    }
}
