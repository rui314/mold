//! Re-encode each compilation unit (CU) in two passes. We scan its DIEs
//! to choose encodings and find references, then read them again as we
//! write the output. This avoids building a tree of DIEs.
//!
//! Workers rewrite CUs in parallel, so the final CU offsets are unknown
//! until all workers finish. Each worker resolves local references and
//! records the new positions of DIEs needed by other CUs. Once we know
//! the layout, we can patch the remaining references.
use super::abbrev::*;
use super::expr::{self, Reference};
use super::index::{Bitmap, Index};
use super::lists::{self, Kind, Refs};
use super::scopes::Scopes;
use super::strings::{self, Strings};
use super::{AddressTable, Header, Section, Sections, take, uleb};
use crate::arch::Target;
use crate::elf::*;
use mold_common::leb128::{overwrite_uleb, uleb_size, write_uleb};
use rayon::prelude::*;

#[derive(Default)]
struct Unit<'a> {
    // Original offset of this CU in .debug_info.
    base: usize,
    header: Header,
    // Initially a slice of the input section. After rewrite this points
    // to the bytes we wrote, ready for patching cross-unit references.
    data: &'a mut [u8],
    table: Table,
    scopes: Scopes,
    // References in this CU whose targets are relative to .debug_info.
    // The operand position is relative to the start of the CU.
    absolute: Vec<Reference>,
    // The operand offset is relative to .debug_loc or .debug_loclists.
    // The target is relative to either this CU or .debug_info.
    locations: Vec<Reference>,
    addresses: AddressTable,
    // Removing an earlier entry would renumber address indices embedded
    // in expressions. Keep all entries through the highest such index.
    // u64::MAX keeps the whole table when we cannot inspect all uses.
    last_fixed_addr: u64,
    // The list writers need to find base and offset fields in the
    // rewritten DIEs once they know the new positions of the lists.
    loc: Refs,
    rng: Refs,
    keep_ranges: bool,
    // Each sampled use contributes one .debug_str offset. Repeated
    // offsets tell us which strings should get the shortest indices.
    sample: Vec<usize>,
    strp: usize,
    strx: usize,
    strx_savings: usize,
    str_base: Option<usize>,
    external_strings: bool,
    // Input abbreviation code of the root DIE. Zero until we see it.
    root: usize,
    insert_base: bool,
    // Maximum growth of the rewritten CU.
    extra: usize,
}

struct Scan<'a> {
    addr: &'a [u8],
    loc: &'a [u8],
    loclists: &'a [u8],
    lines: &'a [u8],
    strings: &'a Strings,
    offsets: &'a [u8],
}

impl<'a> Unit<'a> {
    // Scan every DIE before committing to an output form. One value
    // can change the encoding for all uses of the same abbreviation.
    fn scan<E: Target>(&mut self, sec: &Scan, sample: bool) -> Option<()> {
        let len = self.data.len();
        let Header { addr_size, fmt, version } = self.header;
        let mut p = &self.data[self.header.size()..];
        // Each bit marks a DIE that must survive. References from a
        // candidate for removal can wait until we know if it survives.
        let mut marked = Bitmap::new(len);
        let last = &mut self.last_fixed_addr;
        let lists = if version == 4 { sec.loc } else { sec.loclists };
        let mut loc_base = None;
        let mut stmt_list = None;
        let mut depth = 0usize;
        let mut ids = Vec::new();
        struct OpenScope {
            index: u32,
            depth: usize,
            first_ref: usize,
        }
        let mut stack: Vec<OpenScope> = Vec::new();
        let mut live_fn_depth = None;
        // A subprogram's last attribute may decide whether it was discarded.
        // Defer its references until then. Each nested scope takes its own
        // suffix of this vector when it closes.
        let mut pending = Vec::new();
        while !p.is_empty() {
            let begin = (len - p.len()) as u32;
            // The next sibling or the parent's null DIE ends this scope.
            if live_fn_depth == Some(depth) {
                live_fn_depth = None;
            }
            if let Some(s) = stack.pop_if(|s| s.depth == depth) {
                self.scopes.close(s.index, begin, &pending[s.first_ref..]);
                pending.truncate(s.first_ref);
            }
            let code = usize::try_from(uleb(&mut p)?).ok()?;
            if code == 0 {
                depth = depth.checked_sub(1)?;
                continue;
            }
            let decl = self.table.decls.get_mut(code)?;
            decl.count += 1;
            if depth == 0 {
                if self.root != 0 || decl.tag != DW_TAG_compile_unit {
                    return None;
                }
                self.root = code;
            } else if decl.tag == DW_TAG_compile_unit {
                return None;
            }
            let is_fn = decl.tag == DW_TAG_subprogram;
            let in_candidate = !stack.is_empty();
            let nested = in_candidate && live_fn_depth.is_none() && Scopes::is_nested(decl.tag);
            let first_ref = pending.len();
            let mut low_zero = false;
            let mut has_high_pc = false;
            let mut keep = false;
            for op in &mut decl.ops {
                let attr = match op {
                    Op::Skip(n) => {
                        take(&mut p, *n)?;
                        continue;
                    }
                    Op::Attr(attr) => attr,
                };
                let before = p.len();
                let (value, block) = attr.read::<E>(&mut p, addr_size, fmt)?;
                if attr.output == OMIT {
                    continue;
                }
                // p now points past the operand. For an expression we
                // need the start of its instructions, past the length.
                // For a scalar, subtract width to get its start.
                let width = before - p.len();
                let offset = len - p.len() - block.len();
                match attr.name {
                    DW_AT_addr_base | DW_AT_GNU_addr_base => {
                        if depth != 0 || self.addresses.base.is_some() {
                            return None;
                        }
                        self.addresses.base = Some(usize::try_from(value).ok()?);
                    }
                    DW_AT_loclists_base => loc_base = Some(usize::try_from(value).ok()?),
                    DW_AT_str_offsets_base => {
                        if depth != 0 || self.str_base.is_some() {
                            return None;
                        }
                        self.str_base = Some(usize::try_from(value).ok()?);
                    }
                    DW_AT_macros | DW_AT_GNU_macros => self.external_strings = true,
                    DW_AT_stmt_list => stmt_list = Some(usize::try_from(value).ok()?),
                    DW_AT_low_pc if depth != 0 => {
                        low_zero = match attr.form {
                            DW_FORM_addr => value == 0,
                            DW_FORM_addrx | DW_FORM_addrx1..=DW_FORM_addrx4 => {
                                self.addresses.is_dead(sec.addr, value, addr_size)?
                            }
                            _ => false,
                        };
                        keep |= !low_zero;
                    }
                    DW_AT_high_pc => {
                        has_high_pc = true;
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
                    // We only patch DW_FORM_sec_offset references below.
                    DW_AT_ranges if version == 4 && attr.form != DW_FORM_sec_offset => {
                        self.keep_ranges = true;
                        keep = true;
                    }
                    // A block's ranges describe pieces of the discarded
                    // function. A nested function can have its own code.
                    DW_AT_ranges if nested && Scopes::is_block(decl.tag) => {}
                    // GCC can emit entry_pc for an inlined call in a discarded
                    // function. Only a direct address of zero is a tombstone
                    // here. Index zero in .debug_addr can point to live code.
                    DW_AT_entry_pc if nested && attr.form == DW_FORM_addr && value == 0 => {}
                    DW_AT_ranges | DW_AT_entry_pc => keep = true,
                    // Constants and static locals can remain visible to a
                    // debugger even when the enclosing function is discarded.
                    DW_AT_const_value if decl.tag == DW_TAG_variable => keep = true,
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
                        if is_fn || in_candidate {
                            pending.push(target)
                        } else {
                            marked.mark(target)?
                        }
                    }
                    DW_FORM_ref_addr => self.absolute.push(Reference {
                        offset: offset - width,
                        value: usize::try_from(value).ok()?,
                        size: width as u8,
                        absolute: true,
                        leb: false,
                    }),
                    DW_FORM_strx | DW_FORM_strx1..=DW_FORM_strx4 => {
                        self.strx += 1;
                        self.strx_savings += (width - 1).min(3);
                        if sample {
                            ids.push(usize::try_from(value).ok()?);
                        }
                    }
                    DW_FORM_strp if version == 5 && depth != 0 => {
                        let i = usize::try_from(value).ok()?;
                        sec.strings.mark(fmt, i)?;
                        self.strp += 1;
                        if sample {
                            self.sample.push(i);
                        }
                    }
                    _ if !block.is_empty() => {
                        let storage = expr::scan::<E>(block, addr_size, fmt, last, |mut r| {
                            if r.absolute {
                                r.offset += offset;
                                self.absolute.push(r);
                            } else {
                                marked.mark(r.value as u32)?;
                            }
                            Some(())
                        })?;
                        keep |= storage && decl.tag == DW_TAG_variable;
                    }
                    _ if expr::is_list(attr.name, attr.form) => {
                        let value = usize::try_from(value).ok()?;
                        let off = if attr.form == DW_FORM_loclistx {
                            expr::list_offset::<E>(lists, loc_base?, value, fmt)?
                        } else {
                            *last = u64::MAX;
                            value
                        };
                        let storage = expr::scan_list::<E>(lists, off, self.header, last, |r| {
                            if !r.absolute {
                                marked.mark(r.value as u32)?
                            }
                            self.locations.push(r);
                            Some(())
                        })?;
                        keep |= storage && decl.tag == DW_TAG_variable;
                    }
                    // Never renumber direct or opaque list operands.
                    DW_FORM_sec_offset
                        if matches!(
                            attr.name,
                            DW_AT_start_scope | DW_AT_ranges | DW_AT_GNU_locviews
                        ) =>
                    {
                        *last = u64::MAX
                    }
                    DW_FORM_block | DW_FORM_block1 | DW_FORM_block2 | DW_FORM_block4
                        if attr.name != DW_AT_const_value =>
                    {
                        *last = u64::MAX
                    }
                    _ => {}
                }
            }
            // A declaration can lack a PC range altogether. Require both
            // a zero low_pc and a high_pc to identify discarded code.
            let discarded_fn = is_fn && low_zero && has_high_pc && !keep && live_fn_depth.is_none();
            if nested || discarded_fn {
                let index = self.scopes.open(begin, stack.last().map(|s| s.index));
                stack.push(OpenScope { index, depth, first_ref });
            }
            if let Some(scope) = stack.last() {
                if keep {
                    self.scopes.keep(scope.index);
                    // Keep the whole body of a live nested function.
                    if is_fn && live_fn_depth.is_none() {
                        live_fn_depth = Some(depth);
                    }
                }
            } else {
                for target in pending.drain(..) {
                    marked.mark(target)?;
                }
            }
            depth += usize::from(decl.children);
        }
        if depth != 0 || self.root == 0 {
            return None;
        }
        self.scopes.mark_referenced(&marked);
        if self.str_base.is_some()
            && let Some(off) = stmt_list
        {
            // The line table is still at its input offset in the buffer.
            // Only the output DW_AT_stmt_list needs the new offset.
            self.external_strings |=
                super::line::independent_strings::<E>(sec.lines.get(off..)?).is_none();
        }
        // A strx can precede DW_AT_str_offsets_base on the root DIE.
        // Resolve the sampled indices once we have seen all attributes.
        if self.strx != 0 {
            let entries = strings::entries::<E>(sec.offsets, self.str_base?, fmt)?;
            for id in ids {
                self.sample.push(fmt.read::<E>(entries, id.checked_mul(fmt.offset_size())?)?);
            }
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

// The scan reads the original DIE operands. The writer uses these
// tables to translate them to the layout of the other debug sections.
struct Tables<'a> {
    line: &'a Offsets,
    macros: &'a Offsets,
    strings: Option<[strings::Shared; 2]>,
    offsets: &'a [u8],
}

fn copy(out: &mut [u8], bytes: &[u8]) -> usize {
    out[..bytes.len()].copy_from_slice(bytes);
    bytes.len()
}

impl<'a> Unit<'a> {
    fn prepare(&mut self, strings: bool) -> Option<()> {
        // DWARF 4 has no DW_FORM_strx, even in a link with DWARF 5 CUs.
        let strings = strings && self.header.version == 5;
        // A CU using only strp may have no string offset table. When
        // converting to strx, add the shared table's base to the root DIE.
        self.insert_base = strings && self.strp != 0 && self.str_base.is_none();
        self.extra += self.table.recode(self.insert_base.then_some(self.root), strings);
        if strings {
            // A shared index fits in four ULEB bytes. A one-byte index can
            // grow by three bytes. strx_savings accounts for operands that
            // are already wider.
            self.extra += 3 * self.strx - self.strx_savings;
        }
        self.extra += self.header.fmt.offset_size() * usize::from(self.insert_base);
        u32::try_from(self.data.len().checked_add(self.extra)?).ok()?;
        Some(())
    }

    fn capacity(&self) -> usize {
        self.data.len() + self.extra
    }

    /// Writes the CU to `out` and fills in the new CU-relative offsets
    /// of the DIEs listed in `targets`. Once all CU sizes are known, the
    /// caller adds the CU's final offset in `.debug_info`.
    fn rewrite<E: Target>(
        &mut self,
        tables: &Tables,
        targets: &mut Offsets,
        out: &'a mut [u8],
    ) -> Option<()> {
        // Only now do we know which DIEs other CUs refer to. Each dead
        // range covers a whole subtree that we can skip without decoding.
        let dead = std::mem::take(&mut self.scopes).dead(self.base, targets);
        let Header { addr_size, fmt, version } = self.header;
        // Strings::build replaced the old table entries with the new indices.
        let shared = tables.strings.as_ref().map(|s| &s[fmt as usize]);
        let strx_map = if self.strx != 0 && shared.is_some() {
            strings::entries::<E>(tables.offsets, self.str_base?, fmt)?
        } else {
            &[]
        };
        let data = &*self.data;
        // Only this worker needs the full map of old to new DIE offsets.
        // Copy out the entries in targets before dropping the map.
        let mut die_offsets = Index::new(data.len() + 1);
        let mut dead = dead.into_iter().peekable();
        // p is the unread input. Each operation writes or reserves its
        // operand at pos and returns the number of bytes it used.
        let mut p = &data[self.header.size()..];
        let mut pos = copy(out, &data[..self.header.size()]);

        // The scan recorded all potential targets. Rebuild the list of
        // references at their new positions, skipping discarded DIEs.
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
            if let Some(r) = dead.peek()
                && begin == r.start as usize
            {
                p = &data[r.end as usize..];
                dead.next();
                continue;
            }
            // A sibling can point to a null DIE. The empty entry at
            // decls[0] lets us copy it like any other DIE.
            die_offsets.push(begin, pos as u32);
            let code = usize::try_from(uleb(&mut p)?).ok()?;
            let decl = self.table.decls.get(code)?;
            let new = decl.code as usize;
            pos += if code == new {
                copy(&mut out[pos..], &data[begin..data.len() - p.len()])
            } else {
                write_uleb(&mut out[pos..], new as u64)
            };

            for op in &decl.ops {
                let attr = match op {
                    Op::Skip(n) => {
                        pos += copy(&mut out[pos..], take(&mut p, *n)?);
                        continue;
                    }
                    Op::Attr(attr) => attr,
                };
                let input = p;
                let (v, block) = attr.read::<E>(&mut p, addr_size, fmt)?;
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
                            // The root DIE may also gain a string base.
                            let base_size =
                                if self.insert_base { fmt.offset_size() as u64 } else { 0 };
                            let span_bound = pos as u64 + (v - old_pos) * 5 + base_size;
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
                    DW_FORM_addrx | DW_FORM_addrx1..=DW_FORM_addrx4
                        if !self.addresses.map.is_empty() =>
                    {
                        let value = *self.addresses.map.get(usize::try_from(v).ok()?)?;
                        if attr.output == DW_FORM_addrx {
                            write_uleb(dst, value as u64)
                        } else {
                            write_uint::<E>(dst.get_mut(..bytes.len())?, value as u64);
                            bytes.len()
                        }
                    }
                    DW_FORM_strx if shared.is_some() => {
                        // strp gives a .debug_str offset directly. For strx,
                        // look up the old index in the CU's remapped table.
                        let new_index = if attr.form == DW_FORM_strp {
                            shared?.index.get(usize::try_from(v).ok()?)? as usize
                        } else {
                            let old_index = usize::try_from(v).ok()?;
                            fmt.read::<E>(strx_map, old_index.checked_mul(fmt.offset_size())?)?
                        };
                        write_uleb(dst, new_index as u64)
                    }
                    DW_FORM_udata if attr.form != attr.output => write_uleb(dst, v),
                    // GNU macros can also use data4 or data8. Offsets only
                    // decrease, so the original operand width still suffices.
                    _ if matches!(attr.name, DW_AT_macros | DW_AT_GNU_macros) => {
                        let offset = super::lookup(tables.macros, usize::try_from(v).ok()?)?;
                        write_uint::<E>(&mut dst[..bytes.len()], offset as u64);
                        bytes.len()
                    }
                    DW_FORM_sec_offset => {
                        let mut offset = usize::try_from(v).ok()?;
                        let at = pos as u32;
                        match (version, attr.name) {
                            (_, DW_AT_stmt_list) => offset = super::lookup(tables.line, offset)?,
                            (_, DW_AT_addr_base | DW_AT_GNU_addr_base) => {
                                offset = self.addresses.base?
                            }
                            (_, DW_AT_start_scope | DW_AT_ranges) => self.rng.direct.push(at),
                            (5, DW_AT_str_offsets_base) if shared.is_some() => {
                                offset = shared?.base
                            }
                            (5, DW_AT_rnglists_base) => self.rng.set_base(at)?,
                            (5, DW_AT_loclists_base) => self.loc.set_base(at)?,
                            (5, DW_AT_GNU_locviews) => self.loc.direct.push(at),
                            (5, _) if expr::is_list(attr.name, attr.form) => {
                                self.loc.direct.push(at)
                            }
                            _ => {}
                        }
                        fmt.write::<E>(dst, 0, offset)?;
                        fmt.offset_size()
                    }
                    // List indices stay the same. Record which lists survived.
                    DW_FORM_loclistx => {
                        self.loc.indices.push(u32::try_from(v).ok()?);
                        copy(dst, bytes)
                    }
                    DW_FORM_rnglistx => {
                        self.rng.indices.push(u32::try_from(v).ok()?);
                        copy(dst, bytes)
                    }
                    _ if !block.is_empty() => {
                        // The length prefix is part of the operand, but
                        // expression offsets start at the first instruction.
                        let expr_start = pos + bytes.len() - block.len();
                        expr::scan::<E>(
                            block,
                            addr_size,
                            fmt,
                            &mut self.last_fixed_addr,
                            |mut r| {
                                r.offset += expr_start;
                                defer(r);
                                Some(())
                            },
                        )?;
                        copy(dst, bytes)
                    }
                    _ => copy(dst, bytes),
                };
            }
            if self.insert_base && code == self.root {
                fmt.write::<E>(out, pos, shared?.base)?;
                pos += fmt.offset_size();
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
        fmt.set_length::<E>(self.data, pos)
    }
}

// Merge adjacent equal entries without assuming that address zero is dead.
// Keep every index used by an expression unchanged, including operands
// inside nested expressions and shared location lists.
fn compact_addresses<E: Target>(
    data: &mut Vec<u8>,
    prefix: usize,
    units: &mut [Unit],
) -> Option<()> {
    let mut users: Vec<_> = units
        .iter_mut()
        .filter_map(|u| {
            let base = u.addresses.base?;
            (base >= prefix).then_some((base, u))
        })
        .collect();
    if users.is_empty() {
        return Some(());
    }
    // DW_AT_addr_base points just past the contribution header. Match
    // all CUs using each table as we walk .debug_addr in section order.
    users.sort_unstable_by_key(|x| x.0);
    let mut rest = users.as_mut_slice();
    super::ranges::rewrite::<E>(data, prefix, |table, old, fmt, out| {
        let header = fmt.len_size() + 4;
        let w = super::address_size::<E>(&table[fmt.len_size()..])?;
        let start = old + header;
        let n = rest.partition_point(|x| x.0 <= start);
        let group = rest.split_off_mut(..n)?;
        for (base, u) in &mut *group {
            if *base != start || u.header.addr_size != w {
                return None;
            }
            u.addresses.base = Some(out.len() + header);
        }
        let input = &table[header..];
        if !input.len().is_multiple_of(w) || input.len() / w > u32::MAX as usize {
            return None;
        }
        // A shared table can move, but folding its entries would require
        // a single index map that respects every CU's fixed indices.
        let [(_, u)] = group else {
            out.extend_from_slice(table);
            return Some(());
        };
        out.extend_from_slice(&table[..header]);
        let mut map = Vec::with_capacity(input.len() / w);
        let mut next = 0;
        for (i, a) in input.chunks_exact(w).enumerate() {
            if i as u64 <= u.last_fixed_addr || !out.ends_with(a) {
                out.extend_from_slice(a);
                next += 1;
            }
            map.push(next - 1);
        }
        if map.len() > next as usize {
            u.addresses.map = map;
        }
        Some(())
    })?;
    rest.is_empty().then_some(())
}

// DWARF 4 range lists have no header or offset table. Sort references
// from surviving DIEs by section offset and copy only the lists they use.
fn compact_ranges<E: Target>(sec: &mut Section, units: &mut [Unit]) -> Option<()> {
    if sec.data.len() == sec.prefix || units.iter().any(|u| u.keep_ranges) {
        return Some(());
    }
    let mut refs = Vec::new();
    for (i, u) in units.iter().enumerate() {
        if u.header.version == 4 {
            for &at in &u.rng.direct {
                let offset = u.header.fmt.read::<E>(u.data, at as usize)?;
                if offset >= sec.prefix {
                    refs.push((offset, i, at));
                }
            }
        }
    }
    refs.par_sort_unstable_by_key(|r| r.0);

    let data = &mut sec.data;
    let mut pos = sec.prefix;
    let mut refs = refs.into_iter().peekable();
    while let Some(&(mut src, i, _)) = refs.peek() {
        let width = units[i].header.addr_size;
        let read = |p: &[u8]| if width == 4 { E::read_u32(p) as u64 } else { E::read_u64(p) };
        let max = u64::MAX >> (64 - 8 * width);
        let mut last = None;
        loop {
            // Several DIEs can refer to one list or share a suffix.
            // Patch each reference just before copying its first pair.
            while let Some((_, i, at)) = refs.next_if(|r| r.0 == src) {
                let u = &mut units[i];
                if u.header.addr_size != width {
                    return None;
                }
                u.header.fmt.write::<E>(u.data, at as usize, pos)?;
                last = None; // Never merge across a list boundary.
            }

            let at = src;
            let pair = data.get(at..)?.get(..2 * width)?;
            let (lo, hi) = (read(pair), read(&pair[width..]));
            src += 2 * width;
            if refs.peek().is_some_and(|r| r.0 < src) {
                return None; // Reference into the middle of a pair.
            }

            // Keep (0, 0) and base selection entries. Other equal pairs
            // are empty ranges, including mold's (1, 1) tombstones.
            if lo == hi && lo != 0 && lo != max {
                continue;
            }
            if lo < hi && last == Some(lo) {
                data.copy_within(at + width..src, pos - width);
            } else {
                data.copy_within(at..src, pos);
                pos += 2 * width;
            }
            if lo == 0 && hi == 0 {
                break;
            }
            // A base selection entry starts a new sequence of offsets.
            last = (lo < hi).then_some(hi);
        }
    }
    data.truncate(pos);
    Some(())
}

// All CU offsets are now known. Resolve references from both .debug_info
// and location lists before comparing any lists for equality.
fn fix_references<E: Target>(
    units: &mut [Unit],
    targets: &Offsets,
    loc: &mut Section,
    loclists: &mut Section,
    prefix: usize,
) -> Option<()> {
    let resolve = |old: usize| {
        if old < prefix {
            return Some(old);
        }
        let i = targets.binary_search_by_key(&old, |x| x.0).ok()?;
        Some(targets[i].1)
    };
    let mut refs4 = Vec::new();
    let mut refs5 = Vec::new();
    for u in units {
        for r in u.absolute.drain(..) {
            patch::<E>(u.data, r.offset, r.size, r.leb, resolve(r.value)?)?;
        }
        let refs = if u.header.version == 4 { &mut refs4 } else { &mut refs5 };
        for mut r in u.locations.drain(..) {
            if r.absolute {
                r.value = resolve(r.value)?
            }
            refs.push(r);
        }
    }
    patch_lists::<E>(loc, refs4)?;
    patch_lists::<E>(loclists, refs5)
}

fn patch_lists<E: Target>(section: &mut Section, mut lists: Vec<Reference>) -> Option<()> {
    // Two attributes can share the same list. Only accept shared
    // operands when both uses agree on their new value.
    lists.sort_unstable_by_key(|r| r.offset);
    let mut end = section.prefix;
    lists.dedup_by_key(|r| (r.offset, r.value, r.size, r.leb));
    for r in lists {
        if r.offset < end {
            return None;
        }
        patch::<E>(&mut section.data, r.offset, r.size, r.leb, r.value)?;
        end = r.offset + r.size as usize;
    }
    Some(())
}

fn collect_strings(units: &mut [Unit], mut strings: Strings) -> Option<Strings> {
    // A macro or line table with indexed strings still needs its original
    // numbering. In this case we can still compact the DIEs and lists.
    let mut used = false;
    for u in units {
        if u.external_strings && u.str_base.is_some() {
            return None;
        }
        used |= u.strp + u.strx != 0;
        if let Some(base) = u.str_base {
            strings.bases.push((base, u.header.fmt));
        }
        strings.sample[u.header.fmt as usize].append(&mut u.sample);
        strings.savings += (u.header.fmt.offset_size() - 1) * u.strp + u.strx_savings;
    }
    used.then_some(strings)
}

fn write_abbreviations<E: Target>(abbrev: &mut Section, units: &mut [Unit]) -> Option<()> {
    abbrev.data.truncate(abbrev.prefix);
    let mut previous = None;
    for u in units {
        // LTO often shares one input table among many adjacent CUs.
        // Preserve that sharing when the edits to the table agree.
        let pos = u.header.abbrev_pos();
        let source = u.header.fmt.read::<E>(u.data, pos)?;
        let offset = match previous {
            Some((src, off)) if src == source && abbrev.data[off..] == u.table.bytes => off,
            _ => {
                let off = abbrev.data.len();
                abbrev.data.extend_from_slice(&u.table.bytes);
                previous = Some((source, off));
                off
            }
        };
        u.header.fmt.write::<E>(u.data, pos, offset)?;
    }
    Some(())
}

pub(super) fn compact<E: Target>(
    sec: &mut Sections,
    line: &Offsets,
    macros: &Offsets,
) -> Option<Vec<(usize, usize)>> {
    let info = &mut sec.info;
    let abbrev = &mut sec.abbrev;
    let original = info.data.len();
    let mut input = std::mem::take(&mut info.data);
    let (head, mut data) = input.split_at_mut_checked(info.prefix)?;

    // Split the section at CU boundaries before handing it to workers.
    let mut inputs = Vec::new();
    let mut num_v5 = 0;
    while !data.is_empty() {
        let offset = original - data.len();
        let (header, size) = super::unit_header::<E>(data)?;
        let unit = data.split_off_mut(..size)?;
        // Number only the CUs eligible for string sampling.
        inputs.push((offset, header, unit, num_v5));
        num_v5 += usize::from(header.version == 5);
    }
    if inputs.is_empty() {
        return None;
    }
    let strings = Strings::new(sec.string_size);
    let scan = Scan {
        addr: &sec.addr.data,
        loc: &sec.loc.data,
        loclists: &sec.loclists.data,
        lines: &sec.line.data,
        strings: &strings,
        offsets: &sec.str_offsets.data,
    };
    // Sample up to 32 evenly spaced DWARF 5 CUs for string frequencies.
    let samples = num_v5.min(32);
    let sample_count = |i: usize| (i * samples + num_v5 / 2) / num_v5;
    let mut units = inputs
        .into_par_iter()
        .map(|(base, header, data, i)| {
            let offset = header.fmt.read::<E>(data, header.abbrev_pos())?;
            let table =
                Table::parse(abbrev.data.get(offset..)?, header.addr_size, header.fmt, data.len())?;
            let mut u = Unit { base, header, data, table, ..Unit::default() };
            let sample = header.version == 5 && sample_count(i) != sample_count(i + 1);
            u.scan::<E>(&scan, sample)?;
            Some(u)
        })
        .collect::<Option<Vec<_>>>()?;

    // Sort by the original .debug_info offset of each target DIE.
    // All targets in a CU then occupy a contiguous slice, so the worker
    // rewriting that CU can fill in their new offsets without locking.
    let mut targets: Vec<_> = units
        .iter()
        .flat_map(|u| u.absolute.iter().chain(&u.locations))
        .filter(|r| r.absolute && r.value >= info.prefix)
        .map(|r| (r.value, 0))
        .collect();
    targets.sort_unstable();
    targets.dedup();

    let strings = collect_strings(&mut units, strings);
    let mut offsets = Vec::new();
    let (addr, strings) = rayon::join(
        || compact_addresses::<E>(&mut sec.addr.data, sec.addr.prefix, &mut units),
        || strings?.build::<E>(&mut sec.str_offsets.data, sec.str_offsets.prefix, &mut offsets),
    );
    addr?;
    let tables = Tables { line, macros, strings, offsets: &sec.str_offsets.data };
    units.par_iter_mut().try_for_each(|u| u.prepare(tables.strings.is_some()))?;

    // Give each worker a disjoint slice. A recoded attribute may be
    // longer even when the whole CU shrinks. Only the bytes actually
    // written are copied to the output file.
    let capacity = units.iter().try_fold(info.prefix, |n, u| n.checked_add(u.capacity()))?;
    if capacity > isize::MAX as usize {
        return None;
    }
    info.data = vec![0; capacity];
    info.data[..info.prefix].copy_from_slice(head);
    let mut out = &mut info.data[info.prefix..];
    let mut rest = targets.as_mut_slice();

    // Each job owns a slice of the output buffer and the reference
    // targets that fall inside its CU. Keep the slices in input order.
    struct Job<'a, 'buf> {
        unit: &'a mut Unit<'buf>,
        targets: &'a mut Offsets,
        output: &'buf mut [u8],
        start: usize,
    }
    let mut jobs = Vec::with_capacity(units.len());
    for unit in &mut units {
        let end = unit.base + unit.data.len();
        let n = rest.partition_point(|&(offset, _)| offset < end);
        let targets = rest.split_off_mut(..n)?;
        let start = capacity - out.len();
        let output = out.split_off_mut(..unit.capacity())?;
        jobs.push(Job { unit, targets, output, start });
    }
    if !rest.is_empty() {
        return None;
    }
    jobs.par_iter_mut().try_for_each(|job| {
        // The unit retains its output slice for patching after layout.
        let output = std::mem::take(&mut job.output);
        job.unit.rewrite::<E>(&tables, job.targets, output)
    })?;
    if tables.strings.is_some() {
        // The workers are done using the old tables as index maps.
        sec.str_offsets.data = offsets;
    }

    // Each worker writes at job.start in the scratch buffer. Only the
    // bytes it used count toward the next CU's offset in .debug_info.
    // Add each CU's final base to the target offsets its worker supplied.
    let mut map = Vec::with_capacity(jobs.len() + 1);
    let mut next = info.prefix;
    if info.prefix != 0 {
        info.ranges.push(0..info.prefix);
    }
    for job in jobs {
        map.push((job.unit.base, next));
        for (_, target) in job.targets {
            *target = target.checked_add(next)?;
        }
        let size = job.unit.data.len();
        info.ranges.push(job.start..job.start + size);
        next += size;
    }
    // Include the section end so consecutive offsets give each CU's
    // size, even for the last CU.
    map.push((original, next));

    write_abbreviations::<E>(abbrev, &mut units)?;
    fix_references::<E>(&mut units, &targets, &mut sec.loc, &mut sec.loclists, info.prefix)?;
    sec.loclists.ranges = lists::compact::<E>(
        &mut sec.loclists.data,
        sec.loclists.prefix,
        Kind::Location,
        &[],
        units.iter_mut().map(|u| (&mut *u.data, &u.loc, &u.addresses, u.header.fmt)),
    )?;
    compact_ranges::<E>(&mut sec.ranges, &mut units)?;
    sec.rnglists.ranges = lists::compact::<E>(
        &mut sec.rnglists.data,
        sec.rnglists.prefix,
        Kind::Range,
        &sec.addr.data,
        units
            .iter_mut()
            .filter(|u| u.header.version == 5)
            .map(|u| (&mut *u.data, &u.rng, &u.addresses, u.header.fmt)),
    )?;
    Some(map)
}
