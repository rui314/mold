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
use super::index::Index;
use super::{Format, Section, Sections, take, uleb};
use crate::arch::Target;
use crate::elf::*;
use mold_common::leb128::{overwrite_uleb, uleb_size, write_uleb};
use rayon::prelude::*;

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

// All CU offsets are now known. Resolve references from both .debug_info
// and .debug_loclists.
fn fix_references<E: Target>(
    units: &mut [Unit],
    targets: &Offsets,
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
    let mut lists = Vec::new();
    for u in units {
        for r in u.absolute.drain(..) {
            patch::<E>(u.data, r.offset, r.size, r.leb, resolve(r.value)?)?;
        }
        for mut r in u.locations.drain(..) {
            if r.absolute {
                r.value = resolve(r.value)?
            }
            lists.push(r);
        }
    }
    // Two attributes can share the same list. Only accept shared
    // operands when both uses agree on their new value.
    lists.sort_unstable_by_key(|r| r.offset);
    let mut end = loclists.prefix;
    lists.dedup_by_key(|r| (r.offset, r.value, r.size, r.leb));
    for r in lists {
        if r.offset < end {
            return None;
        }
        patch::<E>(&mut loclists.data, r.offset, r.size, r.leb, r.value)?;
        end = r.offset + r.size as usize;
    }
    Some(())
}

fn write_abbreviations<E: Target>(abbrev: &mut Section, units: &mut [Unit]) -> Option<()> {
    abbrev.data.truncate(abbrev.prefix);
    let mut previous = None;
    for u in units {
        // LTO often shares one input table among many adjacent CUs.
        // Preserve that sharing when the edits to the table agree.
        let pos = u.fmt.abbrev_pos();
        let source = u.fmt.read::<E>(u.data, pos)?;
        let offset = match previous {
            Some((src, off)) if src == source && abbrev.data[off..] == u.table.bytes => off,
            _ => {
                let off = abbrev.data.len();
                abbrev.data.extend_from_slice(&u.table.bytes);
                previous = Some((source, off));
                off
            }
        };
        u.fmt.write::<E>(u.data, pos, offset)?;
    }
    Some(())
}

pub(super) fn compact<E: Target>(sec: &mut Sections) -> Option<Vec<(usize, usize)>> {
    let info = &mut sec.info;
    let abbrev = &mut sec.abbrev;
    let original = info.data.len();
    let mut input = std::mem::take(&mut info.data);
    let (head, mut data) = input.split_at_mut_checked(info.prefix)?;

    // Split the section at CU boundaries before handing it to workers.
    let mut inputs = Vec::new();
    while !data.is_empty() {
        let offset = original - data.len();
        let (fmt, size) = super::unit_size::<E>(data)?;
        let unit = data.split_off_mut(..size)?;
        inputs.push((offset, fmt, unit));
    }
    if inputs.is_empty() {
        return None;
    }
    let scan = Scan { lists: &sec.loclists.data };
    let mut units = inputs
        .into_par_iter()
        .map(|(base, fmt, data)| {
            let addr_size = data[fmt.len_size() + 3] as usize;
            let offset = fmt.read::<E>(data, fmt.abbrev_pos())?;
            let table = Table::parse(abbrev.data.get(offset..)?, addr_size, fmt, data.len())?;
            let mut u = Unit { base, fmt, addr_size, data, table, ..Unit::default() };
            u.scan::<E>(&scan)?;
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

    units.par_iter_mut().try_for_each(Unit::prepare)?;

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
        job.unit.rewrite::<E>(job.targets, output)
    })?;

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
    fix_references::<E>(&mut units, &targets, &mut sec.loclists, info.prefix)?;
    Some(map)
}
