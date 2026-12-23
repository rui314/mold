//! This file implements identical code folding: it merges functions whose
//! code is identical into one copy, as mold's ELF linker does with --icf.
//! On macOS, folding is part of an ordinary link. The macOS linker folds
//! functions at -O1 and above or with -deduplicate, and this linker folds
//! them unless -no_deduplicate is given.
//!
//! Only functions in __TEXT,__text, the code section, are folded. Two of
//! them can share one copy when their bytes, relocations and unwind
//! information are all identical, and no one can tell that they were
//! folded, that is, no one compares their addresses. Mach-O object files
//! have no address-significance table like ELF's .llvm_addrsig, so, as
//! with mold's --icf=safe, the linker assumes that any reference to a
//! function other than a call or a jump takes its address, and so does
//! exporting it (see passes::compute_address_significance). Some functions
//! need no such check, because their addresses mean nothing by declaration:
//! a C++ inline function that clang marks as one the linker may hide
//! (.weak_def_can_be_hidden, given to one with unnamed_addr), once the link
//! hides it, and any Swift function. The macOS linker folds those even if
//! their addresses are taken or they are exported, and so do we.
//!
//! The common ICF algorithm folds mutually recursive functions as
//! a group. The macOS linker only folds a pair after folding their
//! callees, so it leaves such cycles apart.

use std::cmp::Reverse;
use std::sync::atomic::{AtomicBool, Ordering};

use mold_common::icf::{self, Digest, Icf, finish_digest};
use mold_common::notice;
use mold_common::siphash::SipHash13_128;
use rayon::prelude::*;

use crate::arch::Target;
use crate::context::Context;
use crate::input_files::{FileId, ObjectFile};
use crate::input_sections::{
    FdeRecord, InputSection, InputSectionId, Reloc, RelocTarget, subsec_name_rank,
};
use crate::macho::*;

/// A stable identifier for what a relocation edge points at.
#[derive(PartialEq, Eq)]
enum Edge {
    /// A candidate subsection, compared by its evolving hash.
    Candidate(u32),
    /// Anything else, compared by identity.
    Isec(usize, u64),
    Sym(usize),
}

// As in ELF, use the offset field for the candidate index while building
// the graph, then for the leader's input section ID. Regular sections
// have offset zero until layout. Synthetic sections placed by the linker
// may already have an offset and are never candidates.
impl InputSection {
    fn icf_index(&self) -> Option<u32> {
        if self.is_placed() {
            return None;
        }
        self.offset().checked_sub(1)
    }

    fn set_icf_index(&self, index: u32) {
        self.set_offset(index + 1);
    }

    fn icf_leader(&self) -> InputSectionId {
        self.icf_index().unwrap()
    }
}

/// Whether each subsection is a function whose address is insignificant
/// by declaration, which ld-prime folds even where the address is taken
/// or exported: one the link auto-hid or a Swift function (see below).
fn insignificant_sections<E: Target>(ctx: &Context<E>) -> Vec<bool> {
    let flags: Vec<AtomicBool> = (0..ctx.isecs.len()).map(|_| AtomicBool::new(false)).collect();
    ctx.objs.par_iter().enumerate().for_each(|(i, obj)| {
        if obj.is_reachable {
            mark_auto_hidden(ctx, i, obj, &flags);
            mark_swift_functions(ctx, i, obj, &flags);
        }
    });
    flags.into_iter().map(AtomicBool::into_inner).collect()
}

/// Marks the functions of object `i` the link auto-hid: a global, not
/// private extern, whose definition carries N_WEAK_DEF | N_WEAK_REF
/// (.weak_def_can_be_hidden), which clang gives an inline function
/// with unnamed_addr. A private extern one is hidden anyway and is
/// folded as any other hidden function.
fn mark_auto_hidden<E: Target>(ctx: &Context<E>, i: usize, obj: &ObjectFile, flags: &[AtomicBool]) {
    let r = obj.global_range();
    for (msym, &sym_id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
        let sym = &ctx.symbols[sym_id];
        if !msym.is_stab()
            && msym.n_type & N_PEXT == 0
            && msym.desc.get() & (N_WEAK_DEF | N_WEAK_REF) == N_WEAK_DEF | N_WEAK_REF
            && sym.is_private_extern()
            && sym.file() == Some(FileId::Obj(i as u32))
            && let Some(isec) = sym.input_section()
        {
            flags[isec as usize].store(true, Ordering::Relaxed);
        }
    }
}

/// Marks the Swift functions of object `i`: those whose subsection
/// ld-prime names (see InputSection::label) by a symbol Swift mangled,
/// "_$s...". Swift promises no function an address of its own, so
/// ld-prime folds one even where its address is taken (a coroutine's
/// resume function, a value witness) or it is exported; it goes by the
/// subsection's name only, so another label at the function's start that
/// outranks the Swift one keeps it apart. An @objc thunk ("...To"), which
/// an Objective-C method list names, is no such function: ld-prime folds
/// one only as it folds a C function (SwiftyMarkdown's unimplemented
/// init()'s thunk stays apart from the identical init() it calls for).
fn mark_swift_functions<E: Target>(
    ctx: &Context<E>,
    i: usize,
    obj: &ObjectFile,
    flags: &[AtomicBool],
) {
    // Only a function whose address is taken needs to be one; most
    // subsections Swift names so are its metadata, of other sections.
    let is_swift = |name: &[u8]| name.starts_with(b"_$s") && !name.ends_with(b"To");
    let syms = obj.mach_syms.iter().zip(&obj.symbols);
    if !syms.clone().any(|(msym, &id)| msym.ty() == N_SECT && is_swift(ctx.symbols[id].name())) {
        return;
    }

    // Rank the labels at the start of each such function. An alternate
    // entry point names a subsection only if no other label does.
    let mut labels = Vec::new();
    for (msym, &id) in syms {
        if msym.is_stab() || msym.ty() != N_SECT {
            continue;
        }
        let sym = &ctx.symbols[id];
        let Some(isec) = sym.input_section() else { continue };
        if sym.value != 0
            || sym.file() != Some(FileId::Obj(i as u32))
            || !ctx.isecs[isec].is_address_taken()
            || !is_text_function(ctx, &ctx.isecs[isec])
        {
            continue;
        }
        let entry = msym.desc.get() & N_ALT_ENTRY == 0;
        labels.push((isec, entry, subsec_name_rank(msym, sym.name()), sym.name()));
    }
    labels.sort_unstable();
    for run in labels.chunk_by(|a, b| a.0 == b.0) {
        let &(isec, _, _, name) = run.last().unwrap();
        if is_swift(name) {
            flags[isec as usize].store(true, Ordering::Relaxed);
        }
    }
}

/// Whether a subsection is a function of __TEXT,__text (ld64 folds no
/// other section) in the output.
fn is_text_function<E: Target>(ctx: &Context<E>, isec: &InputSection) -> bool {
    let hdr = isec.hdr(&ctx.objs[isec.file as usize]);
    isec.is_emitted() && hdr.segname_is(b"__TEXT") && hdr.sectname_is(b"__text")
}

/// Whether each subsection is a function -keep_duplicate or
/// -keep_duplicates_list names, a local one too, or one with a DTrace
/// probe site, which is neither folded nor folded into.
fn kept_sections<E: Target>(ctx: &Context<E>) -> Vec<bool> {
    let kept: Vec<AtomicBool> = (0..ctx.isecs.len()).map(|_| AtomicBool::new(false)).collect();
    let keep = &ctx.args.keep_duplicates;
    if !keep.is_empty() {
        ctx.symbols.syms.par_iter().for_each(|sym| {
            if matches!(sym.file(), Some(FileId::Obj(_)))
                && let Some(isec) = sym.input_section()
                && keep.find(sym.name()) != -1
            {
                kept[isec as usize].store(true, Ordering::Relaxed);
            }
        });
    }
    let mut kept: Vec<bool> = kept.into_iter().map(AtomicBool::into_inner).collect();
    for &isec in ctx.dof_sections.iter().flat_map(|dof| &dof.sites) {
        kept[isec as usize] = true;
    }
    kept
}

/// Fold nonempty functions whose addresses are insignificant, unless
/// -keep_duplicate or a DTrace probe requires a separate copy.
fn is_eligible<E: Target>(
    ctx: &Context<E>,
    insignificant: &[bool],
    kept: &[bool],
    id: usize,
) -> bool {
    let isec = &ctx.isecs[id];
    is_text_function(ctx, isec)
        && !isec.is_placed()
        && isec.size != 0
        && (insignificant[id] || !isec.is_address_taken())
        && !kept[id]
}

/// -verbose_deduplicate reports the savings relative to all functions
/// in __TEXT,__text, including those ineligible for folding.
fn report_folds<E: Target>(ctx: &Context<E>, candidates: &[InputSectionId]) {
    let add = |(n, size): (usize, u64), isec: &InputSection| (n + 1, size + isec.size as u64);
    let folded = candidates.iter().copied().filter(|&id| ctx.isecs[id].icf_leader() != id);
    let (count, size) = folded.map(|id| &ctx.isecs[id]).fold((0, 0), add);
    if count == 0 {
        return;
    }
    let functions = ctx.isecs.iter().filter(|isec| is_text_function(ctx, isec));
    let (total, bytes) = functions.fold((0, 0), add);
    let percent = size as f64 * 100.0 / bytes as f64;
    notice!(
        "code deduplicated functions {count} (size: {size}) out of total {total} (size: {bytes}) ({percent:.2}% size reduction)"
    );
}

/// What relocation `rel` of object `obj` points at, and its addend. A
/// symbol's offset into a candidate moves into the addend, so that
/// references to the same place in equal candidates compare equal.
fn edge_target<E: Target>(ctx: &Context<E>, obj: usize, rel: &Reloc) -> (Edge, i64) {
    let addend = rel.addend(&ctx.objs[obj]);
    match rel.target() {
        RelocTarget::Sym(idx) => {
            let sym_id = ctx.objs[obj].symbols[idx as usize];
            let sym = &ctx.symbols[sym_id];
            // Two exports at the same address may bind to different
            // definitions at load time. Compare such references by name.
            if let Some(isec) = sym.input_section()
                && !sym.binds_at_runtime(ctx)
            {
                let isec = ctx.isecs.resolve(isec as usize);
                if let Some(index) = ctx.isecs[isec].icf_index() {
                    return (Edge::Candidate(index), addend + sym.value as i64);
                }
                return (Edge::Isec(isec, sym.value), addend);
            }
            (Edge::Sym(sym_id as usize), addend)
        }
        RelocTarget::Section(isec) => {
            let isec = ctx.isecs.resolve(isec as usize);
            if let Some(index) = ctx.isecs[isec].icf_index() {
                return (Edge::Candidate(index), addend);
            }
            (Edge::Isec(isec, 0), addend)
        }
    }
}

impl<E: Target> Icf for Context<E> {
    type Section = InputSectionId;

    fn leader_key(&self, id: InputSectionId) -> impl Ord {
        // Layout preserves the input address modulo the section alignment.
        // Raising the first copy's alignment would also preserve any
        // misalignment. Keep the best-aligned function in the group.
        let isec = &self.isecs[id];
        (Reverse(isec.p2align_at(isec.input_addr as u64)), id)
    }

    fn set_leader(&self, id: InputSectionId, leader: InputSectionId) {
        self.isecs[id].set_icf_index(leader);
    }

    // All candidates are in __TEXT,__text. Like ld-prime, fold functions
    // whose sections differ only in attributes such as S_ATTR_NO_DEAD_STRIP.
    fn compute_digest(&self, key: &[u8; 16], id: InputSectionId, edges: &mut Vec<u32>) -> Digest {
        let isec = &self.isecs[id];
        let mut h = SipHash13_128::new(key);
        h.update(&isec.size.to_ne_bytes());
        h.update(&isec.contents().len().to_ne_bytes());
        h.update(isec.contents());
        for rel in isec.rels(&self.objs[isec.file as usize]) {
            h.update(&rel.offset.to_ne_bytes());
            h.update(&rel.ty.to_ne_bytes());
            h.update(&[rel.size, rel.is_pcrel() as u8, rel.is_subtracted() as u8]);
            let (edge, addend) = edge_target(self, isec.file as usize, rel);
            h.update(&addend.to_ne_bytes());
            match edge {
                Edge::Candidate(i) => {
                    h.update(b"c");
                    edges.push(i);
                }
                Edge::Isec(i, v) => {
                    h.update(b"i");
                    h.update(&i.to_ne_bytes());
                    h.update(&v.to_ne_bytes());
                }
                Edge::Sym(s) => {
                    h.update(b"s");
                    h.update(&s.to_ne_bytes());
                }
            }
        }

        // The surviving function's unwind info must describe every copy.
        // A record with an FDE uses DWARF mode whether it came from the
        // input that way or the linker converted it.
        let recs = isec.unwind_offset as usize..(isec.unwind_offset + isec.nunwind) as usize;
        h.update(&isec.nunwind.to_ne_bytes());
        for rec in &self.unwind_records[recs] {
            let encoding = if rec.fde().is_some() { E::UNWIND_MODE_DWARF } else { rec.encoding };
            h.update(&rec.input_offset.to_ne_bytes());
            h.update(&rec.code_len.to_ne_bytes());
            h.update(&encoding.to_ne_bytes());
            let personality = rec.function_personality(self);
            h.update(&personality.map_or(u64::MAX, |p| p as u64).to_ne_bytes());
            let (lsda, off) = rec
                .function_lsda(self)
                .map_or((usize::MAX, 0), |(lsda, off)| (self.isecs.resolve(lsda), off));
            h.update(&lsda.to_ne_bytes());
            h.update(&off.to_ne_bytes());
            if let Some(fde) = rec.fde() {
                hash_dwarf_cfi(self, &mut h, &self.fdes[fde]);
            }
        }
        finish_digest(h)
    }
}

/// Hashes the CIE and the FDE that unwind a function in DWARF mode, with
/// the fields that depend on where the records or their targets are -
/// the CIE pointer, the function's address and the personality and LSDA
/// pointers, which compute_digest hashes as targets - zeroed. Like ELF,
/// it leaves out the length and the trailing DW_CFA_nops, which pad a
/// record to the section's alignment without meaning anything.
fn hash_dwarf_cfi<E: Target>(ctx: &Context<E>, h: &mut SipHash13_128, fde: &FdeRecord) {
    let hash_record = |h: &mut SipHash13_128, body: &[u8]| {
        let len = body.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        h.update(&len.to_ne_bytes());
        h.update(&body[..len]);
    };
    let cie = &ctx.cies[fde.cie as usize];
    let mut buf = cie.data.to_vec();
    if cie.personality.is_some() {
        let pos = cie.personality_offset as usize;
        buf[pos..pos + 4].fill(0);
    }
    hash_record(h, &buf[4..]);

    let pc_size = cie.pc_size();
    let mut buf = fde.data.to_vec();
    buf[4..8 + pc_size].fill(0);
    if fde.lsda.is_some() {
        let pos = fde.lsda_pos(pc_size);
        buf[pos..pos + cie.lsda_size()].fill(0);
    }
    hash_record(h, &buf[4..]);
}

// Check the actual bytes and relocations before redirecting any
// references. At this point edge_target returns the leader's ID for
// every candidate, so calls to two folded functions compare equal.
#[cfg(debug_assertions)]
fn verify_leaders<E: Target>(ctx: &Context<E>, candidates: &[InputSectionId]) {
    for &a in candidates {
        let b = ctx.isecs[a].icf_leader();
        if a == b {
            continue;
        }
        let (x, y) = (&ctx.isecs[a], &ctx.isecs[b]);
        let (xr, yr) = (x.rels(&ctx.objs[x.file as usize]), y.rels(&ctx.objs[y.file as usize]));
        debug_assert_eq!(x.contents(), y.contents());
        debug_assert_eq!(xr.len(), yr.len());
        debug_assert!(xr.iter().zip(yr).all(|(r, s)| {
            r.offset == s.offset
                && r.ty == s.ty
                && r.size == s.size
                && r.is_pcrel() == s.is_pcrel()
                && r.is_subtracted() == s.is_subtracted()
                && edge_target(ctx, x.file as usize, r) == edge_target(ctx, y.file as usize, s)
        }));
    }
}

fn gather_sections<E: Target>(ctx: &Context<E>) -> Vec<InputSectionId> {
    let _t = ctx.timer("gather_sections");
    let insignificant = insignificant_sections(ctx);
    let kept = kept_sections(ctx);
    let candidates: Vec<_> = (0..ctx.isecs.len())
        .into_par_iter()
        .filter(|&i| is_eligible(ctx, &insignificant, &kept, i))
        .map(|i| i as InputSectionId)
        .collect();
    candidates.par_iter().enumerate().for_each(|(i, &id)| {
        debug_assert_eq!(ctx.isecs[id].offset(), 0);
        ctx.isecs[id].set_icf_index(i as u32);
    });
    candidates
}

pub fn icf_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("icf");
    let candidates = gather_sections(ctx);
    icf::find_leaders(ctx, &ctx.timers, &candidates);

    #[cfg(debug_assertions)]
    verify_leaders(ctx, &candidates);
    if ctx.args.verbose_deduplicate {
        report_folds(ctx, &candidates);
    }

    let _t = ctx.timer("sweep");
    for id in candidates {
        let leader = ctx.isecs[id].icf_leader();
        ctx.isecs[id].set_offset(0);
        if id != leader {
            ctx.isecs[id].replacement = leader;
            ctx.isecs[id].set_icf_removed();
        }
    }
}
