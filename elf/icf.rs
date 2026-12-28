//! ELF section selection and graph construction for identical code folding.
//! See mold_common::icf for the algorithm.

use std::collections::HashMap;

use mold_common::icf::{self, Digest, Icf, finish_digest};
use mold_common::perf::Counter;
use mold_common::siphash::SipHash13_128;
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::ReportOutput;
use crate::context::Context;
use crate::elf::*;
use crate::input_files::{FileId, ObjId};
use crate::input_sections::{InputSection, SectionRef};
use crate::symbol::{OriginValue, Symbol, SymbolId, is_c_identifier};

fn uniquify_cies<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("uniquify_cies");
    let cies = crate::chunks::eh_frame::classify_cies(ctx);
    ctx.objs.par_iter_mut().zip(cies.per_file()).for_each(|(file, classes)| {
        for (cie, &class) in file.cies.iter_mut().zip(classes) {
            cie.icf_idx = class;
        }
    });
}

fn is_eligible<E: Target>(ctx: &Context<E>, isec: &InputSection<E>) -> bool {
    let file = &ctx.objs[isec.file.index()];
    let name: &[u8] = isec.name(file);
    if isec.sh_size == 0
        || !isec.is_alloc()
        || isec.sh_type(file) == SHT_NOBITS
        || is_c_identifier(name)
    {
        return false;
    }
    if isec.sh_flags & SHF_EXECINSTR as u64 != 0 {
        return name != b".init" && name != b".fini";
    }
    // A MIPS jump table holds offsets from the caller's $gp. Identical
    // tables in different files may end up using different GOTs.
    if E::IS_MIPS && isec.rels(file).iter().any(|r| r.r_type() & 0xff == R_MIPS_GPREL32) {
        return false;
    }
    let is_readonly = isec.sh_flags & SHF_WRITE as u64 == 0;
    let is_relro = name.starts_with(b".data.rel.ro");
    is_readonly || is_relro || is_gcc_except_table(name)
}

fn is_gcc_except_table(name: &[u8]) -> bool {
    name == b".gcc_except_table" || name.starts_with(b".gcc_except_table.")
}

// Returns true if the section's address must differ from those of all
// other sections, which is the case if a pointer to the section may be
// compared with another pointer. ICF never merges two such sections, but
// it may merge any number of sections whose addresses don't matter into
// one of them, as no one can tell them apart by address.
fn needs_unique_address<E: Target>(ctx: &Context<E>, isec: &InputSection<E>) -> bool {
    if !isec.is_address_taken() {
        return false;
    }
    if isec.sh_flags & SHF_EXECINSTR as u64 != 0 {
        return !ctx.args.icf_all;
    }
    // .gcc_except_table contains a compiler-generated table. Pointer
    // equality for the section is not significant because only the C++
    // exception handling code will use the table at runtime.
    !ctx.args.ignore_data_address_equality
        && !is_gcc_except_table(isec.name(&ctx.objs[isec.file.index()]))
}

// Returns the vertex index of `to` if a reference from section `from` to
// `to` is an edge of the graph. A reference's hash must identify the
// section that the reference will point to after ICF. A reference to a
// section whose address need not be unique will point to the leader of
// the section's class, so the class identifies it. A section whose
// address must be unique, on the other hand, stays even if it is not the
// leader, so a reference to it is hashed by the section's identity.
// Otherwise, a function returning a pointer to one such section and a
// function returning a pointer to another would be merged.
//
// A reference from a section to itself is an edge in any case: if one
// section is merged into another, the former's references to itself will
// point to the latter, just like the latter's references to itself.
fn edge_target<E: Target>(ctx: &Context<E>, from: SectionRef, to: &InputSection<E>) -> Option<u32> {
    let index = to.icf_index()?;
    (to.section_ref() == from || !needs_unique_address(ctx, to)).then_some(index)
}

fn gather_sections<E: Target>(ctx: &Context<E>) -> Vec<SectionRef> {
    let _t = ctx.timer("gather_sections");

    static ELIGIBLE: Counter = Counter::new("icf_eligibles");
    static NON_ELIGIBLE: Counter = Counter::new("icf_non_eligibles");

    // Count the number of eligible input sections for each input file
    // and turn the counts into starting indices with a prefix sum.
    let counts: Vec<usize> = ctx
        .objs
        .par_iter()
        .map(|file| {
            let mut count = 0;
            let mut non_eligible = 0;
            for isec in file.input_sections() {
                if !isec.is_alive() {
                    continue;
                }
                if is_eligible(ctx, isec) {
                    isec.set_icf_index(0);
                    count += 1;
                } else {
                    non_eligible += 1;
                }
            }
            ELIGIBLE.add(count as i64);
            NON_ELIGIBLE.add(non_eligible);
            count
        })
        .collect();

    let init = SectionRef { file: ObjId(0), shndx: 0 };
    icf::collect_sections(&counts, init, |i, base, out| {
        let file = ctx.objs.live_file(i);
        let mut local = 0;
        for isec in file.input_sections() {
            if isec.icf_index().is_some() {
                isec.set_icf_index(base + local as u32);
                out[local] = isec.section_ref();
                local += 1;
            }
        }
        debug_assert_eq!(local, out.len());
    })
}

impl<E: Target> Icf for Context<E> {
    type Section = SectionRef;

    // The section with the smallest key in an equivalence class becomes the
    // leader. A section whose address must be unique takes precedence, so
    // that the sections whose addresses don't matter are merged into it.
    fn leader_key(&self, r: SectionRef) -> impl Ord {
        let isec = self.section(r);
        (!needs_unique_address(self, isec), isec.priority(&self.objs[r.file.index()]))
    }

    fn compute_digest(&self, key: &[u8; 16], r: SectionRef, edges: &mut Vec<u32>) -> Digest {
        let file = &self.objs[r.file.index()];
        let isec = file.section_at(r.shndx);
        let mut h = SipHash13_128::new(key);

        let hash_u32 = |h: &mut SipHash13_128, v: u32| h.update(&v.to_ne_bytes());
        let hash_u64 = |h: &mut SipHash13_128, v: u64| h.update(&v.to_ne_bytes());
        let hash_i64 = |h: &mut SipHash13_128, v: i64| h.update(&v.to_ne_bytes());
        let hash_bytes = |h: &mut SipHash13_128, b: &[u8]| {
            h.update(&b.len().to_ne_bytes());
            h.update(b);
        };

        // Record edges in the order we hash the relocations, including
        // references from FDEs to LSDAs. Without those edges, we could fold
        // identical functions whose exception tables catch different types.
        let mut hash_target = |h: &mut SipHash13_128, id: SymbolId, sym: &Symbol, addend: i64| {
            if sym.file().is_none() || sym.is_imported() {
                // A preemptible definition in this DSO can still have an
                // input section. Preserve its edge as well as its symbol ID.
                if let Some(target) =
                    sym.input_section_ref(self).and_then(|isec| edge_target(self, r, isec))
                {
                    edges.push(target);
                }
                h.update(b"1");
                hash_u64(h, id.0 as u64);
            } else {
                match sym.origin() {
                    OriginValue::Fragment(frag) => {
                        // A string literal shared by two input files may be at
                        // different offsets in their mergeable sections, so
                        // relocations to it can have different symbol values and
                        // addends. Only their sum, the offset in the fragment,
                        // identifies the place.
                        h.update(b"2");
                        hash_u64(h, ((frag.section.0 as u64) << 32) | frag.entry.raw() as u64);
                        hash_u64(h, sym.value.wrapping_add(addend as u64));
                        return;
                    }
                    OriginValue::InputSection(sec) => {
                        let isec = self.input_section(sec);
                        if let Some(target) = edge_target(self, r, isec) {
                            edges.push(target);
                            h.update(b"4");
                        } else {
                            h.update(b"5");
                            hash_u64(h, isec.section_ref().encode());
                        }
                    }
                    _ => {
                        // The symbol is absolute or linker-synthesized. An
                        // absolute symbol in an input file already has its final
                        // value, but one defined by the linker, such as a
                        // --defsym'd symbol, gets its value after ICF.
                        h.update(b"3");
                        if sym.file() == self.internal_obj.map(FileId::Obj) {
                            hash_u64(h, id.0 as u64);
                        }
                    }
                }
            }
            hash_u64(h, sym.value);
            hash_i64(h, addend);
        };

        hash_bytes(&mut h, isec.contents());
        hash_u64(&mut h, isec.sh_flags);
        let fdes = isec.fdes(file);
        h.update(&fdes.len().to_ne_bytes());
        h.update(&isec.rels(file).len().to_ne_bytes());

        for fde in fdes {
            let cie = &file.cies[fde.cie_idx as usize];
            hash_u32(&mut h, cie.icf_idx);
            // Bytes 0 to 4 contain the length of this record, and bytes 4 to 8
            // contain an offset to the CIE. A record may end with any number of
            // DW_CFA_nops, which are zero bytes; LLVM pads the last record of
            // .eh_frame to the section's alignment. Two records that differ only
            // in the number of trailing zeros mean the same thing, so trailing
            // zeros are not hashed.
            let body = &fde.contents::<E>(file)[8..];
            let len = body.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            hash_bytes(&mut h, &body[..len]);
            let rels = fde.rels(file);
            h.update(&rels.len().to_ne_bytes());
            for rel in rels.iter().skip(1) {
                let id = file.base.symbols[rel.r_sym() as usize];
                let addend = file.section_at(cie.section).rel_addend(rel);
                hash_target(&mut h, id, &self.symbols[id], addend);
                hash_u32(&mut h, rel.r_type());
                hash_u64(&mut h, rel.r_offset() - fde.input_offset as u64);
            }
        }

        for rel in isec.rels(file) {
            hash_u64(&mut h, rel.r_offset());
            hash_u32(&mut h, rel.r_type());
            let id = file.base.symbols[rel.r_sym() as usize];
            hash_target(&mut h, id, &self.symbols[id], isec.rel_addend(rel));
        }
        finish_digest(h)
    }

    fn set_leader(&self, r: SectionRef, leader: SectionRef) {
        let isec = self.section(r);
        // A section whose address must be unique stays even if it
        // is not the leader.
        let leader = if needs_unique_address(self, isec) { r } else { leader };
        isec.set_icf_leader(leader);
        if leader != r {
            self.section(leader).update_p2align(isec.p2align());
        }
    }
}

fn print_icf_sections<E: Target>(ctx: &Context<E>, sections: &[SectionRef], output: &ReportOutput) {
    let mut leaders: Vec<(SectionRef, Vec<SectionRef>)> = Vec::new();
    let mut map: HashMap<SectionRef, usize> = HashMap::new();
    for &r in sections {
        let leader = ctx.section(r).icf_leader_in_round();
        if leader != r {
            let idx = *map.entry(leader).or_insert_with(|| {
                leaders.push((leader, Vec::new()));
                leaders.len() - 1
            });
            leaders[idx].1.push(r);
        }
    }
    leaders.sort_unstable_by_key(|(l, _)| ctx.section(*l).priority(&ctx.objs[l.file.index()]));

    output.with_writer("--print-icf-sections", |out| {
        let mut saved = 0usize;
        for (leader, members) in &leaders {
            writeln!(out, "selected section {}", ctx.section_display(*leader))?;
            for m in members {
                writeln!(out, "  removing identical section {}", ctx.section_display(*m))?;
                saved += ctx.section(*leader).contents().len();
            }
        }
        writeln!(out, "ICF saved {saved} bytes")
    });
}

pub fn icf_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("icf");
    if ctx.objs.is_empty() {
        return;
    }
    uniquify_cies(ctx);
    let sections = gather_sections(ctx);
    icf::find_leaders(ctx, &ctx.timers, &sections);

    if let Some(output) = &ctx.args.print_icf_sections {
        print_icf_sections(ctx, &sections, output);
    }

    // Eliminate duplicate sections.
    // Symbols pointing to eliminated sections will be redirected on the fly when
    // exporting to the symtab.
    {
        let _t = ctx.timer("sweep");
        static ELIMINATED: Counter = Counter::new("icf_eliminated");
        ELIMINATED.add(0);
        sections.par_iter().for_each(|&r| {
            let isec = ctx.section(r);
            if isec.icf_leader_in_round() != r {
                isec.set_icf_removed();
                ctx.objs[r.file.index()].kill_section(r.shndx as usize);
                ELIMINATED.increment();
            } else {
                isec.set_offset(u64::MAX);
            }
        });
    }
}
