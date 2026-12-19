//! Re-encode each compilation unit (CU) in two passes. We scan its DIEs
//! to choose encodings and find references, then read them again as we
//! write the output. This avoids building a tree of DIEs.
use super::abbrev::*;
use super::expr::{self, Reference};
use super::index::Index;
use super::{Format, take, uleb};
use crate::arch::Target;
use crate::elf::*;
use mold_common::leb128::{overwrite_uleb, uleb_size, write_uleb};

// In DWARF 5 the version, unit type and address size precede
// debug_abbrev_offset, the last field of a compile unit header.
impl Format {
    fn abbrev_pos(self) -> usize {
        self.len_size() + 4
    }

    fn header_size(self) -> usize {
        self.abbrev_pos() + self.offset_size()
    }
}

#[derive(Default)]
struct Unit<'a> {
    // Original offset of this CU in .debug_info.
    base: usize,
    fmt: Format,
    addr_size: usize,
    // Initially a slice of the input section. After rewrite this points
    // to the bytes we wrote, ready for patching cross-unit references.
    data: &'a mut [u8],
    table: Table,
    // References in this CU whose targets are relative to .debug_info.
    // The operand position is relative to the start of the CU.
    absolute: Vec<Reference>,
    // Operands in .debug_loclists have offsets in that section. Their
    // targets can be relative to either this CU or .debug_info.
    locations: Vec<Reference>,
    // Input abbreviation code of the root DIE. Zero until we see it.
    root: usize,
    // Maximum growth of the rewritten CU.
    extra: usize,
}

struct Scan<'a> {
    lists: &'a [u8],
}

impl<'a> Unit<'a> {
    // Scan every DIE before committing to an output form. One value
    // can change the encoding for all uses of the same abbreviation.
    fn scan<E: Target>(&mut self, sec: &Scan) -> Option<()> {
        let len = self.data.len();
        let addr_size = self.addr_size;
        let mut p = &self.data[self.fmt.header_size()..];
        let mut loc_base = None;
        let mut depth = 0usize;
        while !p.is_empty() {
            let code = usize::try_from(uleb(&mut p)?).ok()?;
            if code == 0 {
                depth = depth.checked_sub(1)?;
                continue;
            }
            let decl = self.table.decls.get_mut(code)?;
            if depth == 0 {
                if self.root != 0 || decl.tag != DW_TAG_compile_unit {
                    return None;
                }
                self.root = code;
            } else if decl.tag == DW_TAG_compile_unit {
                return None;
            }
            for op in &mut decl.ops {
                let attr = match op {
                    Op::Skip(n) => {
                        take(&mut p, *n)?;
                        continue;
                    }
                    Op::Attr(attr) => attr,
                };
                let before = p.len();
                let (value, block) = attr.read::<E>(&mut p, addr_size, self.fmt)?;
                if attr.output == OMIT {
                    continue;
                }
                // p now points past the operand. For an expression we
                // need the start of its instructions, past the length.
                // For a scalar, subtract width to get its start.
                let width = before - p.len();
                let offset = len - p.len() - block.len();
                match attr.name {
                    DW_AT_loclists_base => loc_base = Some(usize::try_from(value).ok()?),
                    DW_AT_high_pc => {
                        // All DIEs using this abbreviation must agree on the form.
                        // Keep the original if even one ULEB would be longer.
                        if attr.output == DW_FORM_udata
                            && attr.form != DW_FORM_udata
                            && uleb_size(value) > width
                        {
                            self.table.bytes[attr.pos as usize] = attr.form as u8;
                            attr.output = attr.form;
                        }
                    }
                    _ => {}
                }
                match attr.form {
                    DW_FORM_ref1..=DW_FORM_ref_udata => {
                        let target = u32::try_from(value).ok()?;
                        if target as usize > len {
                            return None;
                        }
                        // The fixed header never grows. With at most 5x
                        // expansion a narrow reference needs at most
                        // one extra byte when written as a ULEB.
                        if matches!(attr.form, DW_FORM_ref1 | DW_FORM_ref2 | DW_FORM_ref_udata) {
                            self.extra += 1;
                        }
                    }
                    DW_FORM_ref_addr => self.absolute.push(Reference {
                        offset: offset - width,
                        value: usize::try_from(value).ok()?,
                        size: width as u8,
                        absolute: true,
                        leb: false,
                    }),
                    _ if !block.is_empty() => {
                        expr::scan::<E>(block, addr_size, self.fmt, |mut r| {
                            if r.absolute {
                                r.offset += offset;
                                self.absolute.push(r);
                            }
                            Some(())
                        })?;
                    }
                    _ if expr::is_list(attr.name, attr.form) => {
                        let value = usize::try_from(value).ok()?;
                        let off = if attr.form == DW_FORM_loclistx {
                            expr::list_offset::<E>(sec.lists, loc_base?, value, self.fmt)?
                        } else {
                            value
                        };
                        expr::scan_list::<E>(sec.lists, off, addr_size, self.fmt, |r| {
                            self.locations.push(r);
                            Some(())
                        })?;
                    }
                    _ => {}
                }
            }
            depth += usize::from(decl.children);
        }
        if depth != 0 || self.root == 0 {
            return None;
        }
        Some(())
    }
}

// Fixed-width operands can be shorter than a section offset, e.g.
// DW_OP_call2 uses two bytes even in DWARF64.
fn write_uint<E: Target>(dst: &mut [u8], value: u64) {
    let n = dst.len();
    if E::IS_LITTLE {
        dst.copy_from_slice(&value.to_le_bytes()[..n]);
    } else {
        dst.copy_from_slice(&value.to_be_bytes()[8 - n..]);
    }
}

// Forward references have reserved space. Pad with zero ULEB groups
// when their final value fits in fewer bytes. Expressions keep their
// original operand widths so branches within them stay valid.
fn patch<E: Target>(
    data: &mut [u8],
    offset: usize,
    size: u8,
    leb: bool,
    value: usize,
) -> Option<()> {
    let dest = data.get_mut(offset..)?.get_mut(..size as usize)?;
    let bits = dest.len() * if leb { 7 } else { 8 };
    if bits < usize::BITS as usize && value >= 1 << bits {
        return None;
    }
    if leb {
        dest.fill(0x80);
        *dest.last_mut()? = 0;
        overwrite_uleb(dest, value as u64);
    } else {
        write_uint::<E>(dest, value as u64);
    }
    Some(())
}

type Offsets = [(usize, usize)];

fn copy(out: &mut [u8], bytes: &[u8]) -> usize {
    out[..bytes.len()].copy_from_slice(bytes);
    bytes.len()
}

impl<'a> Unit<'a> {
    fn prepare(&mut self) -> Option<()> {
        u32::try_from(self.data.len().checked_add(self.extra)?).ok()?;
        Some(())
    }

    fn capacity(&self) -> usize {
        self.data.len() + self.extra
    }

    /// Writes the CU to `out` and fills in the new CU-relative offsets
    /// of the DIEs listed in `targets`. Once all CU sizes are known, the
    /// caller adds the CU's final offset in `.debug_info`.
    fn rewrite<E: Target>(&mut self, targets: &mut Offsets, out: &'a mut [u8]) -> Option<()> {
        let data = &*self.data;
        let addr_size = self.addr_size;
        // Only this worker needs the full map of old to new DIE offsets.
        // Copy out the entries in targets before dropping the map.
        let mut die_offsets = Index::new(data.len() + 1);
        // p is the unread input. Each operation writes or reserves its
        // operand at pos and returns the number of bytes it used.
        let mut p = &data[self.fmt.header_size()..];
        let mut pos = copy(out, &data[..self.fmt.header_size()]);

        // The scan recorded all potential targets. Rebuild the list of
        // references at their new positions.
        // Resolve CU-relative references here and absolute ones after layout.
        let mut local_refs = Vec::new();
        self.absolute.clear();
        let mut defer = |r: Reference| {
            if r.absolute {
                self.absolute.push(r)
            } else {
                // Local references are much more common. Both ends fit in a CU.
                local_refs.push((r.offset as u32, r.value as u32, r.size, r.leb))
            }
        };

        while !p.is_empty() {
            let begin = data.len() - p.len();
            // A sibling can point to a null DIE. The empty entry at
            // decls[0] lets us copy it like any other DIE.
            die_offsets.push(begin, pos as u32);
            let code = usize::try_from(uleb(&mut p)?).ok()?;
            let decl = self.table.decls.get(code)?;
            pos += copy(&mut out[pos..], &data[begin..data.len() - p.len()]);

            for op in &decl.ops {
                let attr = match op {
                    Op::Skip(n) => {
                        pos += copy(&mut out[pos..], take(&mut p, *n)?);
                        continue;
                    }
                    Op::Attr(attr) => attr,
                };
                let input = p;
                let (v, block) = attr.read::<E>(&mut p, addr_size, self.fmt)?;
                let bytes = &input[..input.len() - p.len()];
                let dst = &mut out[pos..];
                let old_pos = (data.len() - input.len()) as u64;
                pos += match attr.output {
                    OMIT => 0,

                    // A backward reference already has a known target.
                    DW_FORM_ref_udata if v < old_pos => {
                        let new = die_offsets.get(v as usize)?;
                        write_uleb(dst, new as u64)
                    }
                    DW_FORM_ref_addr..=DW_FORM_ref_udata => {
                        let leb = attr.output == DW_FORM_ref_udata;
                        let size = if leb {
                            // Reserve enough bytes now so patching a forward
                            // reference cannot move its own target. Use the
                            // tighter of two bounds on growth, one for the
                            // whole CU and one for the span to the target.
                            // A 32-bit ULEB needs at most five bytes.
                            let span_bound = pos as u64 + (v - old_pos) * 5;
                            let cu_bound = v + self.extra as u64;
                            uleb_size(span_bound.min(cu_bound))
                        } else {
                            bytes.len()
                        };
                        defer(Reference {
                            offset: pos,
                            value: usize::try_from(v).ok()?,
                            size: size as u8,
                            absolute: attr.output == DW_FORM_ref_addr,
                            leb,
                        });
                        size
                    }
                    DW_FORM_udata if attr.form != attr.output => write_uleb(dst, v),
                    _ if !block.is_empty() => {
                        // The length prefix is part of the operand, but
                        // expression offsets start at the first instruction.
                        let expr_start = pos + bytes.len() - block.len();
                        expr::scan::<E>(block, addr_size, self.fmt, |mut r| {
                            r.offset += expr_start;
                            defer(r);
                            Some(())
                        })?;
                        copy(dst, bytes)
                    }
                    _ => copy(dst, bytes),
                };
            }
        }

        // Also translate references to the end of the CU.
        die_offsets.push(data.len(), pos as u32);
        for r in &mut self.locations {
            if !r.absolute {
                r.value = die_offsets.get(r.value)? as usize
            }
        }
        // Publish the new CU-relative offsets of targets used by absolute
        // references. The caller adds the CU's final section offset.
        for (old, new) in targets {
            *new = die_offsets.get(*old - self.base)? as usize;
        }
        self.data = &mut out[..pos];
        for (offset, target, size, leb) in local_refs {
            let value = die_offsets.get(target as usize)?;
            patch::<E>(self.data, offset as usize, size, leb, value as usize)?;
        }
        self.fmt.set_length::<E>(self.data, pos)
    }
}
