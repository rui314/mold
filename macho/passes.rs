//! The linker passes, in the order the driver runs them.

use std::ops::Range;
use std::path::Path;
use std::sync::Mutex;

use mold_common::bits::align_to;
use mold_common::bytes::display;
use mold_common::bytes::split_once;
use mold_common::concurrent_map::{ConcurrentMap, EntryId, FrozenMap};
use mold_common::hyperloglog::HyperLogLog;
use mold_common::path::path_bytes;
use mold_common::worker_local::WorkerLocal;
use mold_common::{error, fatal, notice, warn};
use portable_atomic::AtomicU64;
use rayon::prelude::*;
use sha2::Digest;

use crate::arch::Target;
use crate::chunks::init_offsets::InitFunc;
use crate::chunks::output_section::append_tail;
use crate::chunks::sectcreate::{InputPlace, SectCreateInput, SectCreateSection};
use crate::chunks::{
    self, ChunkHeader, ChunkId, OutputSection, OutputSectionId, OutputSegment, Tail,
    mach_header_size,
};
use crate::cmdline::Treatment;
use crate::context::Context;
use crate::input_files;
use crate::input_files::{
    DataBlob, FileId, ObjcImageInfo, ObjectOrigin, SymbolSlots, add_synthetic_section,
};
use crate::input_files::{is_class_or_protocol_ref_name, standard_section_flags};
use crate::input_sections::{
    InputSection, InputSectionId, InputSections, NO_REPLACEMENT, RelocTarget,
};
use crate::macho::*;
use crate::mapped_file::MappedFile;
use crate::symbol::{
    NEEDS_FUNCTION_GOT, NEEDS_GOT, NEEDS_STUB, Symbol, SymbolId, symbols_in_file_order,
};
use crate::symbol_moves::{Move, MoveOption};

/// Adds the object that owns what the linker synthesizes: the
/// sections standing for merged Objective-C records, folded class
/// references or tentative definitions, and symbols such as
/// __mh_execute_header. It takes part in every pass like an input
/// object with no symbol table of its own, so no pass has to treat
/// synthesized sections and symbols as fileless. mold's
/// create_internal_file.
pub fn create_internal_file<E: Target>(ctx: &mut Context<E>) {
    ctx.internal_obj = Some(ctx.objs.len());
    ctx.objs.push(input_files::ObjectFile::internal());
}

/// Resolves all symbols, following mold's model: every input including
/// each archive member has been parsed already, and resolution ranks
/// competing definitions (strong > weak > a lazy archive member's or a
/// dylib's strong > their weak > common), breaking ties by input order
/// (see ObjectFile::definition_rank). A liveness walk then marks the
/// archive members whose definitions are actually referenced (see
/// mark_live_objects), and the live objects' auto-link options load the
/// libraries they name; objects among those, or a library that changes
/// what an earlier one stands for, have resolution and the walk start
/// over. A final round restricted to live files settles the owners, as
/// in mold's resolve_symbols.
pub fn resolve_symbols<E: Target>(ctx: &mut Context<E>) {
    intern_command_line_symbols(ctx);
    // The final round ranks the dylibs as they were before the last
    // auto-linked ones came: those claim only what is left undefined
    // (see claim_new_dylibs).
    let (ranking, num_dylibs) = loop {
        clear_symbols(ctx);
        let ranking = DylibRanking::new(&ctx.dylibs);
        resolve_symbols_pass(ctx, false, &ranking);
        mark_live_objects(ctx);
        let num_dylibs = ctx.dylibs.len();
        if !crate::reader::load_autolink_deps(ctx) {
            break (ranking, num_dylibs);
        }
    };

    // Now that we know the exact set of input files that are to be
    // included in the output file, redo symbol resolution.
    clear_symbols(ctx);
    resolve_symbols_pass(ctx, true, &ranking);
    claim_locals(ctx);
    if ctx.dylibs.len() > num_dylibs {
        claim_new_dylibs(ctx, num_dylibs);
    }
    hide_lto_symbols(ctx);
}

/// Symbols the command line names exist even when no object mentions
/// them, so that a dylib export can claim them: an app extension's
/// entry point, _NSExtensionMain, lives in Foundation and nothing in the
/// extension references it.
fn intern_command_line_symbols<E: Target>(ctx: &mut Context<E>) {
    let new: Vec<&'static [u8]> = ctx
        .args
        .command_line_symbols()
        .filter(|name| ctx.symbols.lookup(name).is_none())
        .map(|name| mold_common::mem::leak_bytes(name.to_vec()))
        .collect();
    for name in new {
        ctx.symbols.intern(name);
    }
}

/// Resets the resolution of every symbol a file claimed, and of every
/// common one, for a resolution round to start over. Which imports are
/// weak is decided afresh too: the final round counts only the live
/// files' references, as ld-prime ignores those of an archive member it
/// doesn't load (a strong one there would make a weak import strong).
fn clear_symbols<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("clear_symbols");
    ctx.symbols.syms.par_iter_mut().for_each(|sym| {
        sym.set_weak_ref(false);
        sym.set_strong_ref(false);
        if matches!(sym.file(), Some(FileId::Obj(_)) | Some(FileId::Dylib(_))) || sym.is_common() {
            sym.clear_file();
            sym.set_input_section(None);
            sym.value = 0;
            sym.set_weak_def(false);
            sym.set_private_extern(false);
            sym.set_imported(false);
            sym.set_common(false);
            sym.common_p2align = 0;
            sym.set_no_dead_strip(false);
            sym.set_referenced_dynamically(false);
            sym.set_alt_entry(false);
        }
    });
}

/// One resolution round over the objects - all of them, or with
/// `only_alive` just the live ones: definitions race for each symbol by
/// rank and the winners claim it, common symbols merge, and dylib
/// exports claim what the objects leave undefined, the dylibs ranked as
/// `ranking` has them.
fn resolve_symbols_pass<E: Target>(ctx: &mut Context<E>, only_alive: bool, ranking: &DylibRanking) {
    use std::sync::atomic::Ordering;
    let _t = ctx.timer("resolve_symbols_pass");

    let refs = collect_references(ctx, only_alive);
    let commons = live_common_symbols(ctx);
    let best = race_definitions(ctx, only_alive);

    // A command-line alias is a strong definition ahead of the input
    // files (whose priorities start at 1). Reserve its name until
    // add_aliases can give it the address of its base. A reference to
    // the alias need not load an archive member of the same name.
    if !ctx.args.relocatable {
        for (_, alias) in &ctx.args.aliases {
            if let Some(id) = ctx.symbols.lookup(alias) {
                best[id as usize].store(0, Ordering::Relaxed);
                ctx.symbols[id].set_command_line_alias(true);
            }
        }
    }
    claim_definitions(ctx, only_alive, &best);
    merge_common_symbols(ctx, &commons, &best);

    // Record the references seen this round. A symbol is a weak import
    // only if every reference to it is weak: one strong reference
    // anywhere makes it strong (ld64's default, -weak_reference_
    // mismatches non-weak), and so binds it non-weakly and keeps its
    // dylib loaded non-weakly. -weak_reference_mismatches weak has one
    // weak reference make it weak instead, in a final image.
    let weak_wins = ctx.args.weak_reference_mismatches == crate::cmdline::WeakRefMismatches::Weak
        && !ctx.args.relocatable;
    ctx.symbols.syms.par_iter_mut().enumerate().for_each(|(i, sym)| {
        if weak_wins && refs.weak[i].load(Ordering::Relaxed) {
            sym.set_weak_ref(true);
        } else if refs.strong[i].load(Ordering::Relaxed) {
            sym.set_strong_ref(true);
            sym.set_weak_ref(false);
        } else if refs.weak[i].load(Ordering::Relaxed) && !sym.is_strong_ref() {
            sym.set_weak_ref(true);
        }
    });

    // A relocatable link keeps every reference undefined rather than
    // binding it to a dylib.
    if !ctx.args.relocatable {
        claim_dylib_exports(ctx, ranking, &refs.used, &best, &commons);
    }

    // Record the final usage set for downstream passes.
    let used = ctx.symbols.syms.par_iter_mut().zip(&refs.used);
    used.for_each(|(sym, used)| sym.set_used(used.load(Ordering::Relaxed)));
}

/// Which symbols the objects considered in a round reference, and how.
struct References {
    used: Vec<std::sync::atomic::AtomicBool>,
    weak: Vec<std::sync::atomic::AtomicBool>,
    strong: Vec<std::sync::atomic::AtomicBool>,
}

/// Which symbols the files considered this round actually reference.
/// References from dead archive members must not count: they would
/// otherwise demand definitions nothing live needs. What the command
/// line names (-u, -alias, and -e or the default _main of an image that
/// has an entry point) counts as referenced.
fn collect_references<E: Target>(ctx: &Context<E>, only_alive: bool) -> References {
    use std::sync::atomic::{AtomicBool, Ordering};
    let n = ctx.symbols.syms.len();
    let refs = References {
        used: (0..n).map(|_| AtomicBool::new(false)).collect(),
        weak: (0..n).map(|_| AtomicBool::new(false)).collect(),
        strong: (0..n).map(|_| AtomicBool::new(false)).collect(),
    };
    ctx.objs.par_iter().filter(|obj| !only_alive || obj.is_reachable).for_each(|obj| {
        let r = obj.global_range();
        for (msym, &sym_id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
            if msym.is_undef() {
                refs.used[sym_id as usize].store(true, Ordering::Relaxed);
                if msym.desc.get() & N_WEAK_REF != 0 {
                    refs.weak[sym_id as usize].store(true, Ordering::Relaxed);
                } else {
                    refs.strong[sym_id as usize].store(true, Ordering::Relaxed);
                }
            }
        }
        // N_INDR names its target directly. It need not have an
        // accompanying undefined symbol even though clang emits one.
        for &(_, target) in &obj.aliases {
            refs.used[target as usize].store(true, Ordering::Relaxed);
        }
    });

    for name in ctx.args.command_line_symbols() {
        if let Some(id) = ctx.symbols.lookup(name) {
            refs.used[id as usize].store(true, Ordering::Relaxed);
        }
    }
    // So are the classes the hook for those of mergeable libraries
    // binds to (see bundle_hook).
    for id in ctx.bundle_hook.imports() {
        refs.used[id as usize].store(true, Ordering::Relaxed);
        refs.strong[id as usize].store(true, Ordering::Relaxed);
    }
    refs
}

/// The best definition rank of each symbol. Ranks race into it with an
/// atomic minimum, as in mold: the race is order-free because the
/// winner is the same whatever the interleaving, and since each object
/// has a unique priority, exactly one object ends up owning each
/// symbol.
fn race_definitions<E: Target>(ctx: &Context<E>, only_alive: bool) -> Vec<AtomicU64> {
    let best: Vec<AtomicU64> =
        (0..ctx.symbols.syms.len()).map(|_| AtomicU64::new(u64::MAX)).collect();
    ctx.objs.par_iter().filter(|obj| !only_alive || obj.is_reachable).for_each(|obj| {
        obj.race_definitions(&ctx.isecs, ctx.autolink_priority, &best);
    });
    best
}

/// Each object writes the symbols whose race it won. Ranks are unique
/// per object, so every symbol has exactly one writer and the parallel
/// writes are disjoint.
fn claim_definitions<E: Target>(ctx: &mut Context<E>, only_alive: bool, best: &[AtomicU64]) {
    let syms = SymbolSlots::new(&mut ctx.symbols.syms);
    let isecs = &ctx.isecs;
    let autolink_priority = ctx.autolink_priority;
    let objs = ctx.objs.par_iter().enumerate().filter(|(_, obj)| !only_alive || obj.is_reachable);
    objs.for_each(|(obj_idx, obj)| {
        obj.claim_definitions(&syms, obj_idx, isecs, autolink_priority, best);
    });
}

/// The tentative definitions of live objects, in input order: (symbol,
/// size, log2 of the alignment, whether a private external).
fn live_common_symbols<E: Target>(ctx: &Context<E>) -> Vec<(SymbolId, u64, u8, bool)> {
    ctx.objs
        .par_iter()
        .filter(|obj| obj.is_reachable)
        .flat_map_iter(|obj| {
            let r = obj.global_range();
            obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]).filter_map(|(msym, &sym_id)| {
                if !msym.is_stab() && msym.is_extern() && msym.ty() == N_UNDF && msym.is_common() {
                    let p2align = msym.common_p2align();
                    let pext = msym.n_type & N_PEXT != 0 || obj.hidden;
                    Some((sym_id, msym.value.get(), p2align, pext))
                } else {
                    None
                }
            })
        })
        .collect()
}

/// Common symbols merge as in mold, from every common claim once the
/// class-4 winners are known: into the largest size and the greatest
/// alignment of them all, and a private external if any is one (mold's
/// most restrictive visibility), whatever the input order.
fn merge_common_symbols<E: Target>(
    ctx: &mut Context<E>,
    commons: &[(SymbolId, u64, u8, bool)],
    best: &[AtomicU64],
) {
    use std::sync::atomic::Ordering;
    for &(sym_id, size, p2align, pext) in commons {
        if best[sym_id as usize].load(Ordering::Relaxed) >> 40 != 4 {
            continue;
        }
        let sym = &mut ctx.symbols[sym_id];
        sym.value = sym.value.max(size);
        sym.common_p2align = sym.common_p2align.max(p2align);
        if pext {
            sym.set_private_extern(true);
        }
    }
}

/// Dylib exports claim the referenced symbols that no object defines,
/// or that only a lazy archive member does; as among archive members,
/// a strong definition beats a weak one, and of two equally strong an
/// earlier dylib beats a later archive member and vice versa (see
/// dylib_ranks). Of the dylibs `ranking` ranks that export a symbol,
/// the first in search order that exports it strong claims it, or if
/// none does, the first.
fn claim_dylib_exports<E: Target>(
    ctx: &mut Context<E>,
    ranking: &DylibRanking,
    used: &[std::sync::atomic::AtomicBool],
    best: &[AtomicU64],
    commons: &[(SymbolId, u64, u8, bool)],
) {
    use std::sync::atomic::Ordering;
    collect_dylib_symbols(ctx);
    let dylibs = &ctx.dylibs;
    let DylibRanking { ranks, providers } = ranking;
    let order = dylib_search_order(ranks, 0);
    let first = first_exporters(dylibs, &ctx.symbols.syms, &order);
    // A live tentative definition (a common symbol) hides a dylib's
    // definition but under -commons use_dylibs, though not an archive
    // member's real one, which beats it.
    let use_dylibs = ctx.args.commons == crate::cmdline::CommonsMode::UseDylibs;
    let live_commons: hashbrown::HashSet<SymbolId> =
        commons.iter().filter(|_| !use_dylibs).map(|c| c.0).collect();
    ctx.symbols.syms.par_iter_mut().enumerate().for_each(|(i, sym)| {
        let key = first[i].load(Ordering::Relaxed);
        if key == u32::MAX || !used[i].load(Ordering::Relaxed) {
            return;
        }
        let won = best[i].load(Ordering::Relaxed);
        if won >> 40 < 2 || live_commons.contains(&(i as SymbolId)) {
            return;
        }
        // A DTrace symbol binds to no dylib, whatever exports one (see
        // dtrace).
        if crate::dtrace::is_dtrace_symbol(sym.name()) {
            return;
        }
        let dylib_idx = order[(key & !WEAK_EXPORT) as usize];
        // A weak export ranks as a lazy member's weak definition does.
        let weak = if key & WEAK_EXPORT != 0 { 1 << 40 } else { 0 };
        if ranks[dylib_idx] + weak >= won {
            return;
        }
        if sym.is_common() {
            sym.set_common(false);
            sym.value = 0;
            sym.common_p2align = 0;
        }
        let owner = import_from_dylib(sym, dylibs, providers, dylib_idx);
        // -weak_framework / -weak_library / -weak-l: every import from
        // the library is a weak import (ld64 binds it weak-import and
        // marks it N_WEAK_REF), whatever the references say.
        if dylibs[owner].is_weak {
            sym.set_weak_ref(true);
        }
    });
}

/// Brings each dylib's symbols (DylibFile::symbols) up to date with the
/// symbol table: a dylib new to resolution looks up each of its
/// exports, and one that collected its symbols before checks the global
/// symbols interned since. mold interns a shared library's symbols as
/// it reads the library; a Mach-O dylib exports far more than a link
/// uses (an SDK framework's stub tens of thousands of symbols), so only
/// the ones the inputs name are kept.
fn collect_dylib_symbols<E: Target>(ctx: &mut Context<E>) {
    let num_syms = ctx.symbols.syms.len();
    let symbols = &ctx.symbols;
    let seen = ctx.dylibs.iter().filter_map(|d| d.symbols_seen).min().unwrap_or(num_syms);
    let interned: Vec<SymbolId> = (seen as SymbolId..num_syms as SymbolId)
        .into_par_iter()
        .filter(|&id| symbols.lookup(symbols[id].name()) == Some(id))
        .collect();
    ctx.dylibs.par_iter_mut().for_each(|dylib| {
        match dylib.symbols_seen {
            // An SDK framework's stub can export a hundred thousand
            // names, so they are looked up in parallel too.
            None => {
                let names: Vec<&[u8]> = dylib.exports.iter().copied().collect();
                dylib.symbols = names.par_iter().filter_map(|n| symbols.lookup(n)).collect();
            }
            Some(seen) => {
                let new = interned.iter().filter(|&&id| id as usize >= seen);
                let exported = new.filter(|&&id| dylib.exports.contains(symbols[id].name()));
                dylib.symbols.extend(exported);
            }
        }
        dylib.symbols_seen = Some(num_syms);
    });
}

/// For each symbol, the place in `order` of the first of those dylibs
/// that exports it, u32::MAX if none does, a weak export's with
/// WEAK_EXPORT set: a dylib's weak definitions come after every strong
/// one, as in mold's ranks. Each dylib races the place into the symbols
/// it exports with an atomic minimum, as each of mold's shared
/// libraries resolves its own symbols by rank.
fn first_exporters(
    dylibs: &[input_files::DylibFile],
    syms: &[Symbol],
    order: &[usize],
) -> Vec<std::sync::atomic::AtomicU32> {
    use std::sync::atomic::{AtomicU32, Ordering};
    let first: Vec<AtomicU32> =
        (0..syms.len()).into_par_iter().map(|_| AtomicU32::new(u32::MAX)).collect();
    order.par_iter().enumerate().for_each(|(pos, &dylib_idx)| {
        let dylib = &dylibs[dylib_idx];
        for &id in &dylib.symbols {
            let weak = !dylib.weak_exports.is_empty()
                && dylib.weak_exports.contains(syms[id as usize].name());
            let key = if weak { pos as u32 | WEAK_EXPORT } else { pos as u32 };
            first[id as usize].fetch_min(key, Ordering::Relaxed);
        }
    });
    first
}

/// Marks a weak export in first_exporters' places.
const WEAK_EXPORT: u32 = 1 << 31;

/// How resolution ranks the dylibs of the link: the rank each claims
/// symbols with (see dylib_ranks), and those it takes the symbols of
/// its private re-exports from (see merged_providers).
struct DylibRanking {
    ranks: Vec<u64>,
    providers: Vec<Vec<usize>>,
}

impl DylibRanking {
    fn new(dylibs: &[input_files::DylibFile]) -> Self {
        Self { ranks: dylib_ranks(dylibs), providers: merged_providers(dylibs) }
    }
}

/// For each dylib, the dylibs of the link it merged as private
/// re-exports (see `providing_dylib`). An auto-linked library named by
/// an @rpath install name is none: ld-prime takes it for the one the
/// dylib re-exports, which it has loaded already (XCTest's
/// XCUIAutomation, which UI tests' objects auto-link), and binds its
/// symbols to the dylib.
fn merged_providers(dylibs: &[input_files::DylibFile]) -> Vec<Vec<usize>> {
    let by_name: hashbrown::HashMap<&[u8], usize> = (dylibs.iter().enumerate())
        .filter(|(_, d)| !(d.is_autolinked && d.install_name.starts_with(b"@rpath/")))
        .map(|(i, d)| (d.install_name.as_slice(), i))
        .collect();
    dylibs
        .iter()
        .map(|d| {
            d.merged_reexports.iter().filter_map(|n| by_name.get(n.as_slice()).copied()).collect()
        })
        .collect()
}

/// The dylib a symbol found in `dylibs[idx]`'s exports binds to. A
/// private re-export's exports count as the re-exporting dylib's
/// (libswiftDarwin's include libswift_Builtin_float's), but when the
/// library that defines the symbol is in the link itself - named or
/// auto-linked - ld-prime binds to it, whichever of the two comes first.
/// An export that an $ld$previous directive moves to an older library
/// for the target binds to that one.
fn providing_dylib(
    dylibs: &[input_files::DylibFile],
    providers: &[Vec<usize>],
    mut idx: usize,
    name: &[u8],
) -> usize {
    for _ in 0..dylibs.len() {
        match providers[idx].iter().find(|&&p| dylibs[p].exports.contains(name)) {
            Some(&p) => idx = p,
            None => break,
        }
    }
    dylibs[idx].moved_exports.get(name).copied().unwrap_or(idx)
}

/// Makes `sym`, found in `dylibs[idx]`'s exports, an import from the
/// dylib that provides it, and returns that dylib's index.
fn import_from_dylib(
    sym: &mut crate::symbol::Symbol,
    dylibs: &[input_files::DylibFile],
    providers: &[Vec<usize>],
    idx: usize,
) -> usize {
    let owner = providing_dylib(dylibs, providers, idx, sym.name());
    sym.set_file(FileId::Dylib(owner as u32));
    sym.set_imported(true);
    sym.set_extern(true);
    sym.set_input_section(None);
    sym.set_common(false);
    owner
}

/// Lets newly auto-linked dylibs claim still-unresolved symbols. They
/// carry later priorities than every file already resolved, so they
/// can steal nothing - a full re-resolution would reach exactly this
/// outcome, at many times the cost.
fn claim_new_dylibs<E: Target>(ctx: &mut Context<E>, first: usize) {
    use std::sync::atomic::Ordering;
    collect_dylib_symbols(ctx);
    let dylibs = &ctx.dylibs;
    let providers = merged_providers(dylibs);
    let order = dylib_search_order(&dylib_ranks(dylibs), first);
    let exporters = first_exporters(dylibs, &ctx.symbols.syms, &order);
    ctx.symbols.syms.par_iter_mut().enumerate().for_each(|(i, sym)| {
        let key = exporters[i].load(Ordering::Relaxed);
        if key == u32::MAX || !sym.is_used() || sym.is_defined() || sym.is_command_line_alias() {
            return;
        }
        import_from_dylib(sym, dylibs, &providers, order[(key & !WEAK_EXPORT) as usize]);
    });
}

/// The rank with which each dylib's strong exports claim a symbol,
/// comparable with a lazy archive member's (see
/// ObjectFile::definition_rank), lower first; its weak exports rank one
/// class lower, as a member's weak definitions do. A dylib that stands
/// for a library exports moved to has none. ld-prime looks a symbol up
/// in the libraries the command line names, in their order among the
/// other inputs, and only then, after every archive, in the public
/// libraries they re-export: nearest first, a private library in
/// between counting as a step, and among the equally near by the
/// install name of the library that re-exports them, then by their own
/// (a breadth-first walk of each level sorted by name). Then come the
/// libraries auto-link options name, and the ones they re-export
/// likewise. So a symbol of both Foundation and CFNetwork that
/// `-framework Carbon -framework Foundation` finds binds to Foundation,
/// though Carbon re-exports CoreServices, which re-exports CFNetwork.
fn dylib_ranks(dylibs: &[input_files::DylibFile]) -> Vec<u64> {
    let phase = |phase: u64| (2 << 40) | (phase << 32);
    let mut ranks = vec![u64::MAX; dylibs.len()];
    for (i, d) in dylibs.iter().enumerate().filter(|(_, d)| !d.is_implicit) {
        // A library first loaded as a re-export takes the place of its
        // naming.
        let priority = d.named_at.unwrap_or(d.priority) as u64;
        ranks[i] = phase(if d.is_autolinked { 2 } else { 0 }) | priority;
    }
    for autolinked in [false, true] {
        // How near each re-exported library is, and the library that
        // re-exports it there.
        let mut key: Vec<Option<(u32, &[u8])>> = vec![None; dylibs.len()];
        let mut queue: Vec<(usize, u32)> = (0..dylibs.len())
            .filter(|&i| !dylibs[i].is_implicit && dylibs[i].is_autolinked == autolinked)
            .map(|i| (i, 0))
            .collect();
        while let Some((i, depth)) = queue.pop() {
            for edge in &dylibs[i].reexported {
                let (to, k) = (edge.dylib, (depth + edge.hops, edge.via.as_slice()));
                if dylibs[to].is_implicit
                    && ranks[to] == u64::MAX
                    && key[to].is_none_or(|old| k < old)
                {
                    key[to] = Some(k);
                    queue.push((to, k.0));
                }
            }
        }
        let mut reached: Vec<usize> = (0..dylibs.len()).filter(|&i| key[i].is_some()).collect();
        reached.sort_by_key(|&i| (key[i], &dylibs[i].install_name));
        for (n, i) in reached.into_iter().enumerate() {
            ranks[i] = phase(if autolinked { 3 } else { 1 }) | n as u64;
        }
    }
    // One that no named library reaches, if any, comes last.
    for (i, d) in dylibs.iter().enumerate() {
        if ranks[i] == u64::MAX && d.name_source != input_files::NameSource::Moved {
            ranks[i] = phase(4) | d.priority as u64;
        }
    }
    ranks
}

/// The dylibs from `first` on that have a rank, in rank order.
fn dylib_search_order(ranks: &[u64], first: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (first..ranks.len()).filter(|&i| ranks[i] != u64::MAX).collect();
    order.sort_by_key(|&i| ranks[i]);
    order
}

/// Marks archive members whose definitions live code references,
/// walking owner links to a fixed point. A live file's tentative
/// definition loads the member whose real definition beats it, but no
/// member for a tentative definition, which loses to it (mold's
/// common_ref).
fn mark_live_objects<E: Target>(ctx: &mut Context<E>) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    use crate::symbol::NONE;

    let _t = ctx.timer("mark_live_objects");

    // NONE means unvisited. Otherwise record the symbol that first
    // reached this object. Roots are already live, so any non-NONE
    // value will do for them.
    let mut roots = Vec::new();
    let mut live = Vec::with_capacity(ctx.objs.len());
    for (i, obj) in ctx.objs.iter().enumerate() {
        if obj.is_reachable {
            roots.push(i);
        }
        live.push(AtomicU32::new(if obj.is_reachable { 0 } else { NONE }));
    }

    // The symbol owners are fixed for the duration of the walk. Only
    // the worker that claims a member needs to visit it.
    let load = |id: SymbolId, queue: &mut Vec<usize>| {
        if let Some(FileId::Obj(i)) = ctx.symbols[id].file() {
            let flag = &live[i as usize];
            if flag.load(Relaxed) == NONE
                && flag.compare_exchange(NONE, id, Relaxed, Relaxed).is_ok()
            {
                queue.push(i as usize);
            }
        }
    };

    // The entry point, -u symbols and -alias bases can pull in members
    // even if no object refers to them by name.
    for id in crate::dead_strip::initial_undefines(ctx) {
        load(id, &mut roots);
    }

    let walk = |queue: &mut Vec<usize>| {
        while let Some(i) = queue.pop() {
            let obj = &ctx.objs[i];
            let r = obj.global_range();
            for (msym, &id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
                if msym.is_undef() && !(msym.is_common() && ctx.symbols[id].is_common()) {
                    load(id, queue);
                }
            }
            for &(_, id) in &obj.aliases {
                load(id, queue);
            }
        }
    };

    // -why_load reports the first reference in depth-first order.
    if ctx.args.why_load {
        walk(&mut roots);
    } else {
        roots.into_par_iter().for_each_init(Vec::new, |queue, i| {
            queue.push(i);
            walk(queue);
        });
    }

    for (i, (obj, id)) in ctx.objs.iter_mut().zip(live).enumerate() {
        let id = id.into_inner();
        if !obj.is_reachable && id != NONE {
            obj.is_reachable = true;
            if ctx.args.why_load {
                ctx.why_load.insert(i, ctx.symbols[id].name());
            }
        }
    }
}

/// Non-external symbols are private to their object and never compete:
/// each gets its definition directly. Relocations reference them by
/// symbol index just like externals, so they need locations too.
fn claim_locals<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("claim_locals");
    // A local symbol belongs to exactly one object (locals get fresh
    // slots, never interned), so the per-object claims write disjoint
    // symbols and the objects proceed in parallel.
    let syms = SymbolSlots::new(&mut ctx.symbols.syms);
    let isecs = &ctx.isecs;
    ctx.objs.par_iter().enumerate().for_each(|(obj_idx, obj)| {
        obj.initialize_local_symbols(&syms, obj_idx, isecs);
    });
}

/// The objects check_input_versions has checked, and the Objective-C
/// image info flags they merge to (see check_objc_flags).
#[derive(Default)]
pub struct CheckedInputs {
    objs: Vec<bool>,
    objc: Option<ObjcImageInfo>,
}

/// Warns if a dylib with install name `install_name` was built for an
/// OS version, `built_for`, newer than the link's.
fn warn_newer_dylib<E: Target>(ctx: &Context<E>, install_name: &[u8], built_for: u32) {
    let minos = ctx.args.platform_minos;
    if minos != 0 && built_for > minos {
        warn!(
            "building for {}-{}, but linking with dylib '{}' which was built for newer version {}",
            platform_name(ctx.args.platform),
            format_version(minos),
            display(install_name),
            format_version(built_for)
        );
    }
}

/// Checks the deployment target and the Objective-C image info of each
/// live object `checked` doesn't cover yet. Unused archive members must
/// not cause errors or warnings. The driver calls this before LTO, so
/// that bitcode built for another platform stops the link before it is
/// compiled, and again for the objects LTO made or pulled in.
pub fn check_input_versions<E: Target>(ctx: &Context<E>, checked: &mut CheckedInputs) {
    checked.objs.resize(ctx.objs.len(), false);
    for (i, obj) in ctx.objs.iter().enumerate() {
        // The hook for the classes of mergeable libraries is the
        // linker's, for any macOS.
        if !obj.is_reachable || checked.objs[i] || ctx.is_bundle_hook(i) {
            continue;
        }
        checked.objs[i] = true;
        // A -r or -preload output for no platform takes any object.
        if ctx.args.platform != 0 {
            check_object_version(ctx, i);
        }
        if let Some(info) = obj.objc_image_info {
            checked.objc = Some(check_objc_flags(ctx, checked.objc, info, obj.mf));
        }
    }
}

/// Warns of each dylib the link names that was built for a newer OS
/// version than the link's, but not one only re-exported, nor one of
/// the SDK, built for newer OS versions as a matter of course. (A
/// dylib built for another platform is refused as it is read; see
/// input_files::check_dylib_platforms.)
pub fn warn_newer_dylibs<E: Target>(ctx: &Context<E>) {
    for dylib in ctx.dylibs.iter().filter(|d| !d.is_implicit && !d.in_sdk) {
        warn_newer_dylib(ctx, &dylib.install_name, dylib.minos);
    }
}

/// Checks the deployment target of object `i` (see
/// check_input_versions).
fn check_object_version<E: Target>(ctx: &Context<E>, i: usize) {
    let obj = &ctx.objs[i];
    let (platform, minos) = (ctx.args.platform, ctx.args.platform_minos);
    // An object may declare more than one platform; use the deployment
    // target for the platform being linked. ld-prime takes one with no
    // version command (an old one, or one assembled for no OS) for the
    // link's platform, with a warning but where it links firmware
    // (see Args::effective_platform), which takes code built for any
    // platform. The object the linker synthesizes has none either.
    let Some(first) = obj.platform_versions.first() else {
        let assumed = ctx.args.effective_platform();
        if assumed != PLATFORM_FIRMWARE && !ctx.is_internal(i) {
            warn!(
                "no platform load command found in '{}', assuming: {}",
                obj.mf.name.display(),
                platform_name(assumed)
            );
        }
        return;
    };
    let Some(version) = obj.platform_versions.iter().find(|v| v.platform == platform) else {
        // Firmware takes code built for any platform.
        if platform == crate::macho::PLATFORM_FIRMWARE {
            return;
        }
        fatal!(
            "building for '{}', but linking in object file ({}) built for '{}'",
            platform_name(platform),
            obj.mf.name.display(),
            platform_name(first.platform)
        );
    };

    // A merged mergeable dylib is a dylib to this check.
    let merged = ctx.merged_libraries.iter().find(|lib| std::ptr::eq(lib.obj, obj.mf));
    if let Some(lib) = merged {
        warn_newer_dylib(ctx, &lib.install_name, lib.minos);
        return;
    }

    // The SDK version used to compile an input does not constrain its
    // use. -deployment_target_mismatches error makes the first object
    // for a newer OS fail the link, and suppress keeps quiet.
    if minos != 0 && version.minos > minos {
        let msg = format_args!(
            "object file ({}) was built for newer '{}' version ({}) than being linked ({})",
            obj.mf.name.display(),
            platform_name(version.platform),
            format_version(version.minos),
            format_version(minos)
        );
        match ctx.args.deployment_target_mismatches {
            Treatment::Warning => warn!("{msg}"),
            Treatment::Error => fatal!("{msg}"),
            Treatment::Suppress => {}
        }
    }
}

/// Merges the Objective-C image info of an object, `info`, into that of
/// the objects checked before it, `merged`, with ld-prime's
/// diagnostics. The first Swift ABI version stays: another one
/// fails the link (or with $LD_WARN_ON_SWIFT_ABI_VERSION_MISMATCHES
/// draws a warning). An object that has category class properties
/// where those before don't, or lacks them where those before have
/// them, draws a warning - each one that differs from the merged flags,
/// which lose the bit at the first. So does one that differs from the
/// objects with classes before it in signing class_ro_t pointers, if
/// it has classes or signs (an error with -objc_class_ro_signing_mismatch
/// error).
fn check_objc_flags<E: Target>(
    ctx: &Context<E>,
    merged: Option<ObjcImageInfo>,
    info: ObjcImageInfo,
    mf: &MappedFile,
) -> ObjcImageInfo {
    let Some(merged) = merged else { return info };
    let (first, abi) = ((merged.flags >> 8) & 0xff, (info.flags >> 8) & 0xff);
    if first != 0 && abi != 0 && abi != first {
        let (first, file) = (swift_abi_name(first), mf.name.display());
        if ctx.args.warn_swift_abi_mismatches {
            warn!(
                "{file} compiled with a different Swift ABI version ({}), than previous files \
                 ({first})",
                swift_abi_name(abi)
            );
        } else {
            fatal!(
                "not all .o files built with the same Swift ABI version. Started with ({first}), \
                 now found ({}) in {file}",
                swift_abi_name(abi)
            );
        }
    }
    let cat = info.flags & OBJC_HAS_CATEGORY_CLASS_PROPERTIES;
    if cat != merged.flags & OBJC_HAS_CATEGORY_CLASS_PROPERTIES {
        warn!(
            "mixed ObjC ABI, {} compiled {} category class properties",
            mf.name.display(),
            if cat != 0 { "with" } else { "without" }
        );
    }
    let signed = info.flags & OBJC_SIGNED_CLASS_RO != 0;
    if merged.classes
        && (info.classes || signed)
        && signed != (merged.flags & OBJC_SIGNED_CLASS_RO != 0)
    {
        let msg = format!(
            "'{}' {} built with class_ro_t pointer signing enabled, but previous .o file {}",
            mf.name.display(),
            if signed { "was" } else { "was not" },
            if signed { "was not" } else { "was" }
        );
        match ctx.args.objc_class_ro_signing_mismatch {
            Treatment::Error => fatal!("{msg}"),
            _ => warn!("{msg}"),
        }
    }
    chunks::objc_imageinfo::merge_objc_info(merged, info)
}

/// A Swift ABI version, the byte of __objc_imageinfo's flags that holds
/// it, as ld-prime names it.
fn swift_abi_name(v: u32) -> String {
    let name = match v {
        1 => "1.0",
        2 => "1.1",
        3 => "2.0",
        4 => "3.0",
        5 => "4.0",
        6 => "4.1/4.2",
        7 => "5 or later",
        _ => return format!("unknown ABI version 0x{v:02X}"),
    };
    name.to_string()
}

/// Whether a -r link takes in bitcode and nothing else, none of it
/// built for ThinLTO: ld-prime then writes the modules merged into one
/// bitcode file rather than an object, so that the final link still
/// optimizes them as a whole. A Mach-O object of any content, a
/// ThinLTO module or -flto-codegen-only makes it compile them instead.
pub fn links_only_bitcode<E: Target>(ctx: &Context<E>) -> bool {
    let mut modules = crate::lto::live_bitcode_modules(ctx).peekable();
    modules.peek().is_some()
        && !ctx.args.lto_codegen_only
        && modules.all(|module| !module.is_thin)
        && ctx
            .objs
            .iter()
            .enumerate()
            .all(|(i, obj)| !obj.is_reachable || obj.is_lto_input() || ctx.is_internal(i))
}

/// Whether a live file is bitcode, for LTO to compile.
pub fn has_lto_obj<E: Target>(ctx: &Context<E>) -> bool {
    crate::lto::live_bitcode_modules(ctx).next().is_some()
}

/// Replaces the live bitcode modules with the Mach-O objects libLTO
/// compiles them to (see lto::run_plugin).
pub fn do_lto<E: Target>(ctx: &mut Context<E>) {
    let objects = crate::lto::run_plugin(ctx);
    retire_bitcode_placeholders(ctx);
    crate::reader::load_lto_objects(ctx, objects);
}

/// A single LTO output can contain definitions from both hidden
/// archives and ordinary inputs. Apply -hidden-l and -load_hidden
/// only to the symbols the hidden inputs contributed.
fn hide_lto_symbols<E: Target>(ctx: &mut Context<E>) {
    for input in &ctx.lto_inputs {
        if ctx.objs[input.obj].hidden {
            for &id in &input.won {
                let sym = &mut ctx.symbols[id];
                if sym.is_common()
                    || matches!(sym.file(), Some(FileId::Obj(i))
                        if ctx.objs[i as usize].origin == ObjectOrigin::LtoOutput)
                {
                    sym.set_private_extern(true);
                }
            }
        }
    }
}

/// Keep the bitcode definitions that won resolution, for visibility
/// and order files. Retire only the modules just compiled. A reference
/// from the generated code can still pull in another archive member.
fn retire_bitcode_placeholders<E: Target>(ctx: &mut Context<E>) {
    ctx.lto_modules.retain_mut(|module| {
        let obj = &mut ctx.objs[module.obj];
        if !obj.is_reachable {
            return true;
        }
        let mut won = Vec::new();
        if obj.hidden || !module.defined.is_empty() {
            let owner = FileId::Obj(module.obj as u32);
            for (msym, &id) in obj.mach_syms.iter().zip(&obj.symbols) {
                let sym = &ctx.symbols[id];
                if sym.file() == Some(owner) || (msym.is_common() && sym.is_common()) {
                    won.push(id);
                }
            }
        }
        ctx.lto_inputs.push(crate::lto::LtoInput {
            obj: module.obj,
            defined: std::mem::take(&mut module.defined),
            won,
        });
        obj.is_reachable = false;
        obj.mach_syms = std::borrow::Cow::Borrowed(&[]);
        obj.symbols = Vec::new();
        obj.sym_subsecs = Vec::new();
        false
    });
}

/// Hides the subsections of archive members that resolution left
/// dead, so nothing of theirs reaches the output.
pub fn remove_unreachable_files<E: Target>(ctx: &mut Context<E>) {
    for isec in ctx.isecs.iter_mut() {
        if !ctx.objs[isec.file as usize].is_reachable {
            isec.kill();
        }
    }

    // Unwind records and FDEs of dead files go too.
    input_files::remove_dead_unwind_info(ctx);
}

/// -remove_swift_reflection_metadata_sections: drops the Swift
/// reflection metadata from a final image and a -r output alike, as
/// ld-prime drops its subsections as it reads them, before anything can
/// keep them alive. What still refers to them is an error (see
/// check_removed_swift_metadata_refs).
pub fn remove_swift_reflection_metadata<E: Target>(ctx: &mut Context<E>) {
    if !ctx.args.remove_swift_reflection_metadata_sections {
        return;
    }
    let removed: Vec<usize> = (0..ctx.isecs.len())
        .filter(|&i| {
            let isec = &ctx.isecs[i];
            input_files::is_swift_reflection_section(isec.hdr(&ctx.objs[isec.file as usize]))
        })
        .collect();
    for i in removed {
        ctx.isecs[i].kill();
    }
}

/// Reports each live reference to the Swift reflection metadata that
/// -remove_swift_reflection_metadata_sections dropped - such as a type
/// descriptor's to its field descriptor, which every Swift type has -
/// whose target so has no address. (ld-prime fails a final link at the
/// first by address as it writes it, and crashes on a pointer or in a
/// -r link.)
pub fn check_removed_swift_metadata_refs<E: Target>(ctx: &Context<E>) {
    if !ctx.args.remove_swift_reflection_metadata_sections {
        return;
    }
    let removed = |isec: usize| {
        let isec = &ctx.isecs[ctx.isecs.resolve(isec)];
        !isec.is_alive()
            && input_files::is_swift_reflection_section(isec.hdr(&ctx.objs[isec.file as usize]))
    };
    for isec in ctx.isecs.iter().filter(|isec| isec.is_emitted()) {
        let file = &ctx.objs[isec.file as usize];
        for rel in isec.rels(file) {
            let target = match rel.sym(file) {
                Some(id) => ctx.symbols[id].input_section().map(|t| t as usize),
                None => rel.subsec(ctx, file),
            };
            if target.is_some_and(removed) {
                let target = rel.target_name(ctx, file);
                let msg = format_args!("target '{}' does not have address", display(&target));
                isec.fixup_error(ctx, rel.offset, msg);
            }
        }
    }
}

/// ld-prime's diagnostics for static initializers: a warning for each
/// in a dylib bound for the dyld shared cache, where every process
/// would run it, unless -no_warn_inits; with -no_inits, an error listing
/// them all. A build for profiling has initializers by design: an
/// object with an __llvm_prf_ section (clang's -fprofile-instr-generate
/// counters and records) turns both off.
pub fn check_initializers<E: Target>(ctx: &Context<E>) {
    let args = &ctx.args;
    let warn = args.shared_region && args.output_type == MH_DYLIB && !args.no_warn_inits;
    if !warn && !args.no_inits {
        return;
    }
    let profiling = |obj: &input_files::ObjectFile| {
        obj.sect_hdrs.iter().any(|hdr| hdr.sectname().starts_with(b"__llvm_prf_"))
    };
    if ctx.objs.iter().any(|obj| obj.is_reachable && profiling(obj)) {
        return;
    }
    let inits = initializers(ctx);
    if args.no_inits {
        if !inits.is_empty() {
            let list: String =
                inits.iter().map(|(name, file)| format!("{} in {file}\n", display(name))).collect();
            error!("Static initializers:\n{list}");
        }
        return;
    }
    for (name, file) in inits {
        let name = display(name);
        warn!(
            "static initializer '{name}' found in '{file}'. Use -no_inits to make this an \
             error.  Use -no_warn_inits to suppress warning"
        );
    }
}

/// The functions the inputs' __mod_init_func sections point at, by
/// name, with the files that hold the pointers.
fn initializers<E: Target>(ctx: &Context<E>) -> Vec<(&[u8], std::path::Display<'_>)> {
    let mut vec = Vec::new();
    for (i, isec) in ctx.isecs.iter().enumerate() {
        let obj = &ctx.objs[isec.file as usize];
        if !isec.is_alive() || isec.hdr(obj).section_type() != S_MOD_INIT_FUNC_POINTERS {
            continue;
        }
        for rel in initializer_relocs(ctx, i) {
            let name = match rel.target() {
                RelocTarget::Sym(idx) => ctx.symbols[obj.symbols[idx as usize]].name(),
                RelocTarget::Section(target) => {
                    let target = ctx.isecs.resolve(target as usize) as u32;
                    let offset = rel.addend(obj) as u64;
                    obj.symbols
                        .iter()
                        .map(|&id| &ctx.symbols[id])
                        .find(|s| s.input_section() == Some(target) && s.value == offset)
                        .map_or(&b""[..], |s| s.name())
                }
            };
            vec.push((name, obj.mf.name.display()));
        }
    }
    vec
}

/// The relocations naming the functions of the initializer pointers
/// subsection `i` holds, in slot order. A pointer the difference of two
/// symbols makes (a SUBTRACTOR and an UNSIGNED relocation) names the
/// function it adds, as in ld-prime, not the one it subtracts too.
fn initializer_relocs<E: Target>(ctx: &Context<E>, i: usize) -> Vec<crate::input_sections::Reloc> {
    let isec = &ctx.isecs[i];
    let rels = isec.rels(&ctx.objs[isec.file as usize]);
    let mut relocs: Vec<_> = rels.iter().filter(|r| r.ty != E::RELOC_SUBTRACTOR).copied().collect();
    relocs.sort_by_key(|r| r.offset);
    relocs
}

/// With -init_offsets (which chained fixups imply, see
/// Args::init_offsets), replaces __mod_init_func's absolute pointers
/// (which each need a rebase) with 32-bit image-relative offsets in a
/// __TEXT,__init_offsets section (type S_INIT_FUNC_OFFSETS), which
/// dyld runs the same way but never has to fix up.
pub fn convert_init_offsets<E: Target>(ctx: &mut Context<E>) {
    // The function -init names, if it is defined. An undefined one is
    // reported with the other initial undefines.
    let init = ctx.args.init.as_deref().and_then(|name| ctx.symbols.lookup(name));
    let init = init.filter(|&id| ctx.symbols[id].is_defined());
    if !ctx.args.init_offsets {
        // ld-prime runs an -init function only from __init_offsets and
        // drops it here. ld64 named it in LC_ROUTINES_64, which dyld
        // runs before the image's other initializers; so do we, for an
        // image dyld loads, if the function is its own.
        if !ctx.args.without_dyld() {
            ctx.init_routine = init.filter(|&id| ctx.symbols[id].input_section().is_some());
        }
        return;
    }
    // ld-prime makes it the first of the initializer offsets.
    if let Some(id) = init {
        let func = InitFunc::new(ctx, id);
        ctx.init_offsets.init_funcs.push(func);
    }
    // ld-prime runs the hook for the classes of mergeable libraries (see
    // bundle_hook) last, though its object comes first.
    let mut pointers: Vec<usize> = (0..ctx.isecs.len())
        .filter(|&i| {
            let isec = &ctx.isecs[i];
            isec.hdr(&ctx.objs[isec.file as usize]).section_type() == S_MOD_INIT_FUNC_POINTERS
                && isec.is_alive()
        })
        .collect();
    pointers.sort_by_key(|&i| ctx.is_bundle_hook(ctx.isecs[i].file as usize));
    for i in pointers {
        let obj = ctx.isecs[i].file as usize;
        for rel in initializer_relocs(ctx, i) {
            let func = match rel.target() {
                RelocTarget::Sym(idx) => InitFunc::new(ctx, ctx.objs[obj].symbols[idx as usize]),
                RelocTarget::Section(isec) => InitFunc::Local(
                    ctx.isecs.resolve(isec as usize),
                    rel.addend(&ctx.objs[obj]) as u64,
                ),
            };
            ctx.init_offsets.init_funcs.push(func);
        }
        ctx.isecs[i].kill();
    }
}

/// The tentative definitions (common symbols) no definition replaced,
/// in the order the objects' symbol tables first declare them.
fn common_symbols_in_order<E: Target>(ctx: &Context<E>) -> Vec<SymbolId> {
    let mut seen = hashbrown::HashSet::new();
    let mut out = Vec::new();
    for obj in ctx.objs.iter().filter(|obj| obj.is_reachable) {
        let r = obj.global_range();
        for (msym, &id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
            let sym = &ctx.symbols[id];
            if msym.is_common() && sym.is_common() && !sym.is_defined() && seen.insert(id) {
                out.push(id);
            }
        }
    }
    out
}

/// Converts surviving tentative definitions (common symbols) into real
/// definitions in a synthetic __DATA,__common zero-fill section.
pub fn convert_common_symbols<E: Target>(ctx: &mut Context<E>) {
    let internal = ctx.internal_obj.expect("internal object not created yet") as u32;
    for i in common_symbols_in_order(ctx) {
        let sym = &ctx.symbols[i];
        let size = sym.value;
        // An alignment the object gave (.comm's third operand) is kept;
        // without one, ld64 aligns the symbol to its size rounded up to
        // a power of two, at most -max_default_common_align's (a
        // 100000-byte array asks for 32KB by default, which the page
        // then caps with a warning).
        let p2align = if sym.common_p2align != 0 || size == 0 {
            sym.common_p2align
        } else {
            (size.next_power_of_two().trailing_zeros() as u8).min(ctx.args.max_default_common_align)
        };

        let hdr = MachSection {
            sectname: bytes_to_name(b"__common"),
            segname: bytes_to_name(b"__DATA"),
            size: U64::new(size),
            p2align: U32::new(p2align as u32),
            flags: U32::new(S_ZEROFILL),
            ..Default::default()
        };
        let (file, shndx) = add_synthetic_section(ctx, hdr);
        ctx.isecs.push(InputSection::new(file, shndx, p2align, size as u32, &[]));

        let sym = &mut ctx.symbols[i];
        sym.set_file(FileId::Obj(internal));
        sym.set_input_section(Some((ctx.isecs.len() - 1) as u32));
        sym.value = 0;
        sym.set_common(false);
        sym.set_extern(true);
    }
}

/// Marks the literal records a symbol names, other than a temporary
/// (L-prefixed, which the arm64 assembler keeps for relocations to
/// name) or linker-private (l-prefixed, the assembler's ltmpN labels
/// included) one: ld-prime keeps each such record a subsection of its
/// own, merged with no identical copy. So it keeps an __objc_superrefs
/// or __objc_protorefs entry any symbol names, even the ltmpN label of
/// its section's start (see coalesce_objc_refs), unless the section
/// is of the literal-pointer type (see is_class_or_protocol_ref).
fn mark_labeled_literals<E: Target>(ctx: &Context<E>) {
    ctx.symbols.syms.par_iter().for_each(|sym| {
        if let Some(i) = sym.input_section()
            && !sym.name().is_empty()
        {
            let isec = &ctx.isecs[i as usize];
            let hdr = isec.hdr(&ctx.objs[isec.file as usize]);
            let labeled = match hdr.section_type() {
                S_CSTRING_LITERALS | S_4BYTE_LITERALS | S_8BYTE_LITERALS | S_16BYTE_LITERALS => {
                    !sym.name().starts_with(b"l") && !sym.name().starts_with(b"L")
                }
                S_LITERAL_POINTERS => false,
                _ => input_files::is_class_or_protocol_ref(hdr),
            };
            if labeled {
                isec.mark_labeled();
            }
        }
    });
}

/// Merges identical literal elements across all live inputs: the most
/// aligned live copy wins, the first of equals, and the rest redirect
/// to it. Only the elements ld-prime merges take part (see
/// has_mergeable_literals); a labeled record stays apart, and so do
/// copies in sections of different names, as in ld-prime: a class
/// named "Foo" keeps its name in __objc_classname though __cstring has
/// a "Foo" too. Nor does an element that carries a relocation merge,
/// as identical bytes may point at different targets (ld-prime merges
/// a __literal8 record by its bytes, making every copy point where the
/// first does).
///
/// A C string keeps its input offset modulo its section's alignment,
/// as any subsection does (see InputSection::align_offset), and like
/// ld64 ld-prime keeps the copy that alignment favors most (see
/// InputSection::p2align_at): Swift pads the strings of its 16-aligned
/// __objc_methname so that many start at a multiple of 16, and a copy
/// from Swift then wins over clang's, which has no alignment.
///
/// Elements are deduplicated as mold's merged sections deduplicate
/// theirs: each kind of literal has a concurrent hash table sized for
/// 2/3 occupancy from an estimate of its distinct elements, and all
/// copies are inserted in parallel. The copies of an element race for
/// its entry with an atomic minimum of their ranks, so the winner is
/// the same whatever order the threads insert them in.
pub fn merge_literals<E: Target>(ctx: &mut Context<E>) {
    use std::sync::atomic::Ordering;
    mark_labeled_literals(ctx);
    let kinds = literal_kinds(ctx);

    let isecs = &ctx.isecs;
    let literals: Vec<Literal> = isecs
        .par_iter()
        .enumerate()
        .filter_map(|(i, isec)| {
            if !isec.is_emitted() || isec.is_labeled() || isec.nrels != 0 {
                return None;
            }
            let hdr = isec.hdr(&ctx.objs[isec.file as usize]);
            if !input_files::has_mergeable_literals(hdr) {
                return None;
            }
            let kind = LiteralKind::of(hdr);
            Some(Literal {
                hash: xxhash_rust::xxh3::xxh3_64(isec.contents()),
                isec: i as u32,
                kind: kinds.iter().position(|k| *k == kind).unwrap() as u32,
                p2align: isec.p2align_at(isec.input_addr as u64),
            })
        })
        .collect();

    // Estimate the number of distinct elements of each kind. We aim for
    // a 2/3 occupancy ratio. Each chunk fills a 2 KiB sketch of every
    // kind, so chunks are large.
    let sketches = literals
        .par_chunks(1 << 16)
        .map(|chunk| {
            let mut sketches = vec![HyperLogLog::default(); kinds.len()];
            for lit in chunk {
                sketches[lit.kind as usize].insert(lit.hash);
            }
            sketches
        })
        .reduce(
            || vec![HyperLogLog::default(); kinds.len()],
            |a, b| a.into_iter().zip(&b).map(|(a, b)| a.merged(b)).collect(),
        );
    let maps: Vec<ConcurrentMap<AtomicU64>> = sketches
        .par_iter()
        .map(|sketch| ConcurrentMap::with_capacity(sketch.cardinality() as usize * 3 / 2))
        .collect();

    // The hash tables are typically much larger than the cache, so each
    // insertion stalls on a cache miss for its first probe. We know all
    // hashes upfront, so prefetch the bucket a few insertions ahead.
    const LOOKAHEAD: usize = 8;
    let entries: Vec<EntryId> = literals
        .par_iter()
        .enumerate()
        .map(|(i, lit)| {
            if let Some(next) = literals.get(i + LOOKAHEAD) {
                maps[next.kind as usize].prefetch(next.hash);
            }
            let rank = lit.rank();
            let data = isecs[lit.isec as usize].contents();
            let (id, best, _) =
                maps[lit.kind as usize].insert_with(data, lit.hash, || AtomicU64::new(rank));
            // Most insertions find a better rank there already, so the
            // rank is only written when it improves: an atomic update on
            // every insertion would bounce the cache line of a popular
            // element between cores.
            if best.load(Ordering::Relaxed) > rank {
                best.fetch_min(rank, Ordering::Relaxed);
            }
            id
        })
        .collect();
    let maps: Vec<FrozenMap<AtomicU64>> = maps.into_iter().map(ConcurrentMap::freeze).collect();

    // Redirect the losers to the winners. The literals are in subsection
    // order, so each block of subsections finds its own by binary
    // search. The winner keeps its own alignment: a loser's is no
    // stricter.
    const BLOCK: usize = 4096;
    ctx.isecs.par_chunks_mut(BLOCK).enumerate().for_each(|(i, block)| {
        let base = (i * BLOCK) as u32;
        let lo = literals.partition_point(|lit| lit.isec < base);
        let hi = literals.partition_point(|lit| lit.isec < base + block.len() as u32);
        for (lit, &id) in literals[lo..hi].iter().zip(&entries[lo..hi]) {
            let winner = maps[lit.kind as usize].get(id).load(Ordering::Relaxed) as u32;
            if winner != lit.isec {
                block[(lit.isec - base) as usize].replacement = winner;
            }
        }
    });
    input_files::redirect_symbols_to_replacements(ctx);
}

/// A literal element to merge.
struct Literal {
    hash: u64,
    /// The element's subsection.
    isec: InputSectionId,
    /// The index of the element's kind in literal_kinds' list.
    kind: u32,
    /// The element's alignment (see InputSection::p2align_at).
    p2align: u8,
}

impl Literal {
    /// This copy's rank in the race for its element's entry, the lowest
    /// winning: the most aligned copy, and of equals the first in input
    /// order. The low 32 bits are the subsection.
    fn rank(&self) -> u64 {
        (u64::from(u8::MAX - self.p2align) << 32) | u64::from(self.isec)
    }
}

/// The segment, section name and type of a section whose literal
/// elements merge (see has_mergeable_literals): ld-prime merges an
/// element only with copies in sections of the same kind.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct LiteralKind([u8; 16], [u8; 16], u32);

impl LiteralKind {
    fn of(hdr: &MachSection) -> Self {
        Self(hdr.segname, hdr.sectname, hdr.section_type())
    }
}

/// The kinds of the sections whose literal elements merge.
fn literal_kinds<E: Target>(ctx: &Context<E>) -> Vec<LiteralKind> {
    // There are only a few kinds, so a list beats a hash set.
    let add = |mut kinds: Vec<LiteralKind>, kind| {
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
        kinds
    };
    let mut kinds = ctx
        .objs
        .par_iter()
        .flat_map_iter(|obj| obj.sect_hdrs.iter())
        .filter(|hdr| input_files::has_mergeable_literals(hdr))
        .map(LiteralKind::of)
        .fold(Vec::new, add)
        .reduce(Vec::new, |a, b| b.into_iter().fold(a, add));
    kinds.sort_unstable();
    kinds
}

/// Auto-hides eligible weak definitions. Compilers mark a weak
/// definition whose address is never observed with
/// .weak_def_can_be_hidden (a MachSym's desc carries N_WEAK_DEF and
/// N_WEAK_REF together): no one can tell which image's copy they use,
/// so ld64 demotes such symbols to non-external in every kind of
/// output - executables, dylibs and bundles alike - gone from the
/// export trie and the external symbol table, and referenced directly
/// rather than through weak-lookup binds (ld-prime's NetNewsWire
/// dylib hides PLCrashReporter's template constructors this way).
/// The scopes of coalesced copies merge: one plain .weak_definition
/// among them pins the symbol exported, and an -exported_symbols_list
/// naming it does too.
pub fn auto_hide_weak_defs<E: Target>(ctx: &mut Context<E>) {
    if ctx.args.relocatable {
        return;
    }

    // For each symbol, "seen a live weak def" and "every live weak def
    // may be hidden". A C++ debug link has millions of weak-def MachSyms
    // (every inline and template instance), so this reduces over them
    // in parallel into a dense array keyed by the symbol's id - mold's
    // pattern - rather than a serial fold into a hash map. Bit 0 marks
    // a symbol seen; bit 1 marks it as having a def that cannot hide.
    // Both bits are monotonic, so an object can skip the atomic
    // update when another copy has already set the same bits.
    use std::sync::atomic::{AtomicU8, Ordering};
    const SEEN: u8 = 1;
    const NOT_HIDABLE: u8 = 2;
    let flags: Vec<AtomicU8> = (0..ctx.symbols.syms.len()).map(|_| AtomicU8::new(0)).collect();
    ctx.objs.par_iter().for_each(|obj| {
        if !obj.is_reachable {
            return;
        }
        let r = obj.global_range();
        for (msym, &sym_id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
            if !msym.is_weak_def() {
                continue;
            }
            let bits = if msym.desc.get() & N_WEAK_REF != 0 { SEEN } else { SEEN | NOT_HIDABLE };
            mold_common::parallel::atomic_or(&flags[sym_id as usize], bits);
        }
    });

    let exported = ctx.args.exported_symbols.as_ref();
    ctx.symbols.syms.par_iter_mut().zip(&flags).for_each(|(sym, f)| {
        let f = f.load(Ordering::Relaxed);
        if f & SEEN != 0
            && f & NOT_HIDABLE == 0
            && sym.is_weak_def()
            && sym.is_extern()
            && matches!(sym.file(), Some(FileId::Obj(_)))
            && !exported.is_some_and(|exported| exported.find(sym.name()) != -1)
        {
            sym.set_private_extern(true);
        }
    });
}

/// Hide definitions before dead stripping and relocation scanning so
/// they neither keep otherwise unused code alive nor bind as exports.
pub fn hide_all_exports<E: Target>(ctx: &mut Context<E>) {
    if !ctx.args.no_exported_symbols {
        return;
    }
    ctx.symbols.syms.par_iter_mut().for_each(|sym| {
        if matches!(sym.file(), Some(FileId::Obj(_))) {
            sym.set_private_extern(true);
        }
    });
}

/// -exported_symbol(s_list) and -unexported_symbol(s_list) narrow the
/// exports by scope, as -no_exported_symbols does: ld64 turns every
/// definition they leave out into a private extern, in executables,
/// dylibs, bundles and -r outputs alike. Such a symbol is then a local
/// in the symbol table, not a dead-strip root of a dylib, not bound by
/// weak lookup and not counted toward MH_WEAK_DEFINES. The exports
/// -reexported_symbols_list adds are created afterwards, so the lists
/// never hide them. Ported from sold's handle_exported_symbols_list
/// and handle_unexported_symbols_list.
pub fn handle_exported_symbols_list<E: Target>(ctx: &mut Context<E>) {
    let Some(exported) = &ctx.args.exported_symbols else {
        return;
    };
    ctx.symbols.syms.par_iter_mut().for_each(|sym| {
        if matches!(sym.file(), Some(FileId::Obj(_)))
            && sym.is_extern()
            && exported.find(sym.name()) == -1
        {
            sym.set_private_extern(true);
        }
    });
}

pub fn handle_unexported_symbols_list<E: Target>(ctx: &mut Context<E>) {
    let unexported = &ctx.args.unexported_symbols;
    if unexported.is_empty() {
        return;
    }
    ctx.symbols.syms.par_iter_mut().for_each(|sym| {
        if matches!(sym.file(), Some(FileId::Obj(_)))
            && sym.is_extern()
            && unexported.find(sym.name()) != -1
        {
            sym.set_private_extern(true);
        }
    });
}

/// -force_symbols_weak_list and -force_symbols_not_weak_list make the
/// exported definitions they name weak or not (the weak list winning),
/// which dyld then coalesces, or not, at load time: the image calls
/// and points to a forced-weak one as to any weak definition. A hidden
/// one stays as it is, with a warning, by name, if it would change.
pub fn force_symbol_weakness<E: Target>(ctx: &mut Context<E>) {
    let (weak, not_weak) = (&ctx.args.force_weak, &ctx.args.force_not_weak);
    if weak.is_empty() && not_weak.is_empty() {
        return;
    }
    let mut hidden: Vec<(&[u8], bool)> = ctx
        .symbols
        .syms
        .par_iter_mut()
        .filter_map(|sym| {
            if !matches!(sym.file(), Some(FileId::Obj(_))) || sym.input_section().is_none() {
                return None;
            }
            let name = sym.name();
            let force = if weak.find(name) != -1 {
                true
            } else if not_weak.find(name) != -1 {
                false
            } else {
                return None;
            };
            if sym.is_weak_def() == force {
                return None;
            }
            if sym.is_extern() && !sym.is_private_extern() {
                sym.set_weak_def(force);
                return None;
            }
            Some((name, force))
        })
        .collect();
    hidden.par_sort_unstable();
    for (name, weak) in hidden {
        let kind = if weak { "weak" } else { "not-weak" };
        warn!("cannot force to be {kind}, non-external symbol {}", display(name));
    }
}

/// Discards the losing copies of coalesced weak definitions. Symbol
/// resolution picks one definition per weak symbol, but the losing
/// objects' subsections still hold the duplicate bodies - a C++-heavy
/// link would otherwise ship every object's copy of every template
/// instantiation as anonymous dead weight (12MB of clang's 80MB
/// __text). Each losing subsection is redirected to the winner's, the
/// same replacement mechanism literal merging and ICF use, so
/// section-target relocations into a loser resolve into the winning
/// copy. The kept copy stands for all of them whatever their sizes, as
/// in ld64: an inline function compiled at different optimization
/// levels, or a Swift __swift5_typeref string with or without a pad
/// byte, still has one definition, and a loser's bytes, relocations,
/// unwind info and data-in-code go with it (see
/// ObjectFile::weak_def_losers for the copies that stay).
pub fn coalesce_weak_defs<E: Target>(ctx: &mut Context<E>) {
    let losers: Vec<Vec<(u32, u32)>> =
        ctx.objs.par_iter().enumerate().map(|(i, obj)| obj.weak_def_losers(ctx, i)).collect();

    // A C++ debug link can discard millions of template instantiations.
    // For sparse replacements, avoid building a table for all subsections.
    let count: usize = losers.iter().map(Vec::len).sum();
    if count > ctx.isecs.len() / 8 && redirect_weak_defs(&mut ctx.isecs, &losers) {
        return;
    }

    // A later pair can refer to the winner of an earlier one. Follow
    // the redirects in object and symbol order in that case.
    for (loser, winner) in losers.into_iter().flatten() {
        let winner = ctx.isecs.resolve(winner as usize);
        let loser = ctx.isecs.resolve(loser as usize);
        if loser != winner {
            ctx.isecs[loser].replacement = winner as u32;
        }
    }
}

/// Apply the redirects in parallel if every loser has a single winner
/// and no winner is itself a loser. Otherwise leave the subsections
/// untouched so the caller can resolve the pairs in input order.
fn redirect_weak_defs(isecs: &mut InputSections, losers: &[Vec<(u32, u32)>]) -> bool {
    use std::sync::atomic::{AtomicU32, Ordering};

    let targets: Vec<_> =
        (0..isecs.len()).into_par_iter().map(|_| AtomicU32::new(NO_REPLACEMENT)).collect();
    let conflict = losers.par_iter().any(|pairs| {
        pairs.iter().any(|&(loser, winner)| {
            let loser = isecs.resolve(loser as usize);
            let winner = isecs.resolve(winner as usize);
            if loser == winner {
                return false;
            }
            let old = targets[loser].swap(winner as u32, Ordering::Relaxed);
            old != NO_REPLACEMENT && old != winner as u32
        })
    });
    if conflict {
        return false;
    }
    let chain = targets.par_iter().any(|target| {
        let winner = target.load(Ordering::Relaxed);
        winner != NO_REPLACEMENT
            && targets[winner as usize].load(Ordering::Relaxed) != NO_REPLACEMENT
    });
    if chain {
        return false;
    }
    isecs.par_iter_mut().zip(targets).for_each(|(isec, target)| {
        let winner = target.into_inner();
        if winner != NO_REPLACEMENT {
            isec.replacement = winner;
        }
    });
    true
}

/// Reports the symbols live objects define strongly more than once,
/// once resolution settles (and, in a final link, no symbol is
/// undefined), sorted by name: mold's check_duplicate_symbols.
/// Resolution keeps the first strong definition it meets; a weak or
/// common one yields quietly. As in ld-prime, under -dead_strip only a
/// symbol whose kept definition is live is an error, and
/// -allow_dead_duplicates lets one stay whose other definitions are all
/// dead.
pub fn check_duplicate_symbols<E: Target>(ctx: &Context<E>) {
    report_duplicates(ctx, duplicate_symbols(ctx, false));
}

/// Reports, before LTO, the symbols two bitcode files define strongly,
/// whose modules libLTO could not merge. A duplicate between bitcode and
/// a Mach-O object is left to the check after LTO, which finds it in a
/// compiled object (see lto::lto_roots).
pub fn check_bitcode_duplicates<E: Target>(ctx: &Context<E>) {
    if crate::lto::live_bitcode_modules(ctx).nth(1).is_some() {
        report_duplicates(ctx, duplicate_symbols(ctx, true));
    }
}

/// A symbol defined strongly more than once: the file whose definition
/// won, the files whose definitions lost to it, and whether any of the
/// latter is live and the winner is.
struct Duplicate {
    sym: SymbolId,
    winner: usize,
    losers: Vec<usize>,
    any_live: bool,
    winner_live: bool,
}

/// The symbols defined strongly more than once - with `among_bitcode`,
/// by two bitcode files or more.
fn duplicate_symbols<E: Target>(ctx: &Context<E>, among_bitcode: bool) -> Vec<Duplicate> {
    // Bitcode placeholders also use N_ABS, before dead stripping.
    let stripped = !among_bitcode && crate::dead_strip::strips_dead_code(ctx);
    // Each losing definition, and whether it is live.
    let mut losers: Vec<(SymbolId, usize, bool)> = ctx
        .objs
        .par_iter()
        .enumerate()
        .filter(|(_, obj)| obj.is_reachable)
        .flat_map_iter(|(obj_idx, obj)| {
            obj.global_range().filter_map(move |i| {
                let (msym, sym_id) = (&obj.mach_syms[i], obj.symbols[i]);
                if msym.is_stab()
                    || !msym.is_extern()
                    || !matches!(msym.ty(), N_SECT | N_ABS | N_INDR)
                    || msym.desc.get() & N_WEAK_DEF != 0
                    || !matches!(ctx.symbols[sym_id].file(), Some(FileId::Obj(owner))
                        if owner as usize != obj_idx || ctx.symbols[sym_id].is_command_line_alias())
                {
                    return None;
                }
                let isec = obj.symbol_subsec(&ctx.isecs, i);
                // Of definitions without a section only the winner
                // can be referenced.
                let live = match isec {
                    Some((i, _)) => ctx.isecs[i].is_alive(),
                    None => !stripped || msym.ty() == N_SECT,
                };
                Some((sym_id, obj_idx, live))
            })
        })
        .collect();
    losers.sort_by_key(|&(sym_id, obj_idx, _)| (ctx.symbols[sym_id].name(), obj_idx));
    losers.dedup();

    let is_bitcode = |obj: usize| ctx.objs[obj].is_lto_input();
    let mut dups = Vec::new();
    for group in losers.chunk_by(|a, b| a.0 == b.0) {
        let id = group[0].0;
        let sym = &ctx.symbols[id];
        let Some(FileId::Obj(winner)) = sym.file() else { continue };
        let winner = winner as usize;
        let mut losers: Vec<usize> = group.iter().map(|&(_, obj, _)| obj).collect();
        let bitcode = losers.iter().chain([&winner]).filter(|&&obj| is_bitcode(obj)).count();
        if among_bitcode && bitcode < 2 {
            continue;
        }
        losers.sort_by_key(|&obj| ctx.objs[obj].priority);
        dups.push(Duplicate {
            sym: id,
            winner,
            losers,
            any_live: group.iter().any(|&(_, _, live)| live),
            winner_live: among_bitcode || crate::dead_strip::is_live_definition(ctx, sym),
        });
    }
    dups
}

/// Reports duplicate symbols as mold does, an error for each definition
/// that lost: "duplicate symbol: <its file>: <the winner's file>:
/// <name>". A symbol whose kept definition -dead_strip left dead is no
/// error, nor, with -allow_dead_duplicates, one whose losing
/// definitions are all dead.
fn report_duplicates<E: Target>(ctx: &Context<E>, dups: Vec<Duplicate>) {
    let name = |obj: usize| -> String { ctx.objs[obj].mf.name.display().to_string() };
    for dup in dups {
        if !dup.winner_live || (ctx.args.allow_dead_duplicates && !dup.any_live) {
            continue;
        }
        let sym = &ctx.symbols[dup.sym];
        let winner = if sym.is_command_line_alias() {
            "-alias on the command line".to_string()
        } else {
            name(dup.winner)
        };
        for &loser in &dup.losers {
            error!("duplicate symbol: {}: {winner}: {sym}", name(loser));
        }
    }
}

/// -poison_symbol and -poison_symbols_list fail the link on any live
/// reference to a symbol they name, defined in the link or not: each
/// such symbol is listed, by name, with each subsection referring to
/// it, once. A SUBTRACTOR's symbol, subtracted, is no reference.
pub fn check_poisoned_symbols<E: Target>(ctx: &Context<E>) {
    let poisoned = &ctx.args.poisoned;
    if poisoned.is_empty() {
        return;
    }
    let mut refs: Vec<(SymbolId, usize)> = ctx
        .objs
        .par_iter()
        .filter(|obj| obj.is_reachable)
        .flat_map_iter(|obj| obj.subsecs.iter().map(|&id| id as usize))
        .filter(|&isec| ctx.isecs[isec].is_alive())
        .flat_map_iter(|isec| {
            let file = &ctx.objs[ctx.isecs[isec].file as usize];
            (ctx.isecs[isec].rels(file).iter())
                .filter(|rel| rel.ty != E::RELOC_SUBTRACTOR)
                .filter_map(move |rel| rel.sym(file))
                .filter(|&id| poisoned.find(ctx.symbols[id].name()) != -1)
                .map(move |id| (id, isec))
        })
        .collect();
    if refs.is_empty() {
        return;
    }
    // (A stable sort keeps each symbol's references in object order.)
    refs.sort_by_key(|&(id, _)| ctx.symbols[id].name());
    refs.dedup();
    let mut msg = String::from("Use of poisoned symbols:\n");
    for group in refs.chunk_by(|a, b| a.0 == b.0) {
        let sym = &ctx.symbols[group[0].0];
        msg.push_str(&format!("  {sym}, referenced from:\n"));
        for &(_, isec) in group {
            let isec = &ctx.isecs[isec];
            let file = ctx.objs[isec.file as usize].mf.name.display();
            let subsec = isec.name(ctx);
            let subsec = crate::symbol::display_name(&subsec);
            msg.push_str(&format!("      {subsec} in {file}\n"));
        }
    }
    error!("{msg}");
}

/// -warn_commons warns of each tentative definition (common symbol)
/// the link keeps over a dylib's definition of the name (by default; a
/// missing `extern` in a header makes one), once for each such dylib,
/// and -commons error refuses one.
pub fn check_common_conflicts<E: Target>(ctx: &Context<E>) {
    use crate::cmdline::CommonsMode;
    let error = ctx.args.commons == CommonsMode::Error;
    let warn = ctx.args.warn_commons && ctx.args.commons == CommonsMode::IgnoreDylibs;
    if !warn && !error {
        return;
    }
    let mut commons: Vec<SymbolId> = (0..ctx.symbols.syms.len() as u32)
        .into_par_iter()
        .filter(|&id| ctx.symbols[id].is_common() && !ctx.symbols[id].is_defined())
        .collect();
    commons.par_sort_unstable_by_key(|&id| ctx.symbols[id].name());
    for id in commons {
        let sym = &ctx.symbols[id];
        let mut dylibs = ctx.dylibs.iter().filter(|d| d.exports.contains(sym.name())).peekable();
        if dylibs.peek().is_none() {
            continue;
        }
        // The first object declaring it.
        let declares = |obj: &&input_files::ObjectFile| {
            obj.is_reachable
                && (obj.mach_syms.iter().zip(&obj.symbols)).any(|(n, &s)| s == id && n.is_common())
        };
        let Some(obj) = ctx.objs.iter().find(declares) else { continue };
        let (name, obj) = (display(sym.name()), obj.mf.name.display());
        for dylib in dylibs {
            let dylib = dylib.path.display();
            if error {
                error!(
                    "common symbol '{name}' ({obj}) conflicts with definition from dylib '{name}' ({dylib})"
                );
            } else {
                warn!(
                    "using common symbol '{name}' ({obj}) and ignoring definition from dylib '{name}' ({dylib})"
                );
            }
        }
    }
}

/// -warn_weak_exports names, by name, each weak definition the output
/// exports and each definition that overrides a dylib's weak one -
/// what makes dyld coalesce symbols at launch (MH_WEAK_DEFINES) - and
/// -no_weak_exports refuses a final image with any. ld-prime looks
/// once it has found no undefined or duplicate symbol.
pub fn check_weak_exports<E: Target>(ctx: &Context<E>) {
    if !ctx.args.warn_weak_exports && !ctx.args.no_weak_exports {
        return;
    }
    let mut found: Vec<(&[u8], bool)> = (0..ctx.symbols.syms.len() as u32)
        .into_par_iter()
        .filter_map(|id| {
            let sym = &ctx.symbols[id];
            let defined_here = matches!(sym.file(), Some(FileId::Obj(_)));
            if defined_here && sym.exports_weak_def(ctx) {
                Some((sym.name(), false))
            } else if sym.overrides_weak_export(ctx) {
                Some((sym.name(), true))
            } else {
                None
            }
        })
        .collect();
    found.par_sort_unstable();
    if ctx.args.warn_weak_exports {
        for (name, overrides) in &found {
            let name = display(name);
            match overrides {
                true => warn!("overrides weak external symbol: {name}"),
                false => warn!("weak external symbol: {name}"),
            }
        }
    }
    if ctx.args.no_weak_exports && !found.is_empty() && !ctx.args.relocatable {
        error!("output has external weak-def symbols, but -no_weak_exports used");
    }
}

/// The symbols the output refers to that nothing defines. A DTrace
/// symbol is never defined (see dtrace). For an alias of an undefined
/// name, report just the missing base.
fn unresolved_symbols<E: Target>(ctx: &Context<E>) -> Vec<SymbolId> {
    (0..ctx.symbols.syms.len() as SymbolId)
        .into_par_iter()
        .filter(|&id| {
            let sym = &ctx.symbols[id];
            sym.is_used()
                && !sym.is_defined()
                && !sym.is_command_line_alias()
                && !crate::dtrace::is_dtrace_symbol(sym.name())
        })
        .collect()
}

/// With `-undefined dynamic_lookup` (or -U naming one), references to
/// symbols that are still unresolved become flat-namespace imports that
/// dyld resolves against any loaded image at run time.
///
/// An alive object may name a symbol undefined that nothing refers to -
/// a .globl with neither a definition nor a relocation, as XNU declares
/// `SleepToken` under !WITH_CLASSIC_S2R. ld-prime drops such a name
/// without a word: no error (see report_undef_errors), and no import
/// under -undefined dynamic_lookup. Most links have no undefined symbol
/// at all, so the relocations are looked at only when there is one.
pub fn claim_unresolved_symbols<E: Target>(ctx: &mut Context<E>) {
    let undef = unresolved_symbols(ctx);
    if undef.is_empty() {
        return;
    }
    let referenced = referenced_symbols(ctx);
    // A name the command line insists on must resolve, even under
    // -undefined dynamic_lookup or -U: -u, the entry point, a name an
    // export list gives without wildcards, an -alias base. The alias
    // itself counts as defined.
    let initial: hashbrown::HashSet<SymbolId> = crate::dead_strip::initial_undefines(ctx).collect();

    // A -static image has no dyld to look a symbol up at run time, so
    // ld-prime lets none stay undefined, whatever -undefined or -U say.
    let args = &ctx.args;
    let may_look_up = |id: SymbolId| {
        !args.static_link
            && (args.undefined_dynamic_lookup
                || args.allowed_undefined.iter().any(|n| n.as_slice() == ctx.symbols[id].name()))
            && !initial.contains(&id)
    };
    let imports: Vec<SymbolId> = (undef.into_iter())
        .filter(|&id| {
            referenced[id as usize].load(std::sync::atomic::Ordering::Relaxed) && may_look_up(id)
        })
        .collect();
    for id in imports {
        let sym = &mut ctx.symbols[id];
        sym.set_file(FileId::Dylib(u32::MAX));
        sym.set_imported(true);
        sym.set_extern(true);
    }
}

/// Reports references to symbols that are still unresolved, those
/// claim_unresolved_symbols left. ld-prime reports them before
/// duplicate definitions, which it then leaves unreported.
pub fn report_undef_errors<E: Target>(ctx: &mut Context<E>) {
    let undef = unresolved_symbols(ctx);
    if undef.is_empty() {
        return;
    }
    let referenced = referenced_symbols(ctx);
    let initial: hashbrown::HashSet<SymbolId> = crate::dead_strip::initial_undefines(ctx).collect();
    let mut errors: Vec<SymbolId> = (undef.into_iter())
        .filter(|&id| referenced[id as usize].load(std::sync::atomic::Ordering::Relaxed))
        .collect();
    if errors.is_empty() {
        return;
    }

    // ld-prime points at the auto-linked libraries it could not find
    // first, and then reports the symbols by name, each with a file that
    // wants it.
    for msg in std::mem::take(&mut ctx.autolink_misses) {
        warn!("{msg}");
    }
    errors.par_sort_unstable_by_key(|&id| ctx.symbols[id].name());
    let referencers = first_referencers(ctx);
    for id in errors {
        let file: String = match referencers.get(&id) {
            Some(&obj) => ctx.objs[obj].mf.name.display().to_string(),
            None if initial.contains(&id) => "the command line".into(),
            None => "<synthesized>".into(),
        };
        error!("undefined symbol: {}: {}", file, ctx.symbols[id]);
    }
}

/// The first live object that names each symbol undefined.
fn first_referencers<E: Target>(ctx: &Context<E>) -> hashbrown::HashMap<SymbolId, usize> {
    let mut map = hashbrown::HashMap::new();
    for (obj_idx, obj) in ctx.objs.iter().enumerate().filter(|(_, obj)| obj.is_reachable) {
        let r = obj.global_range();
        for (msym, &sym_id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
            if !msym.is_stab() && msym.ty() == N_UNDF && !msym.is_common() {
                map.entry(sym_id).or_insert(obj_idx);
            }
        }
        for &(_, target) in &obj.aliases {
            map.entry(target).or_insert(obj_idx);
        }
    }
    map
}

/// The symbols something in the output refers to: the target of a live
/// relocation, the personality of a live function's unwind record or of
/// its FDE's CIE, an initializer __init_offsets names (whose pointer is
/// gone), or a name -u, -e or -alias insists on.
fn referenced_symbols<E: Target>(ctx: &Context<E>) -> Vec<std::sync::atomic::AtomicBool> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let referenced: Vec<AtomicBool> =
        (0..ctx.symbols.syms.len()).map(|_| AtomicBool::new(false)).collect();
    ctx.isecs.par_iter().filter(|isec| isec.is_alive()).for_each(|isec| {
        let file = &ctx.objs[isec.file as usize];
        for rel in isec.rels(file) {
            if let Some(id) = rel.sym(file) {
                referenced[id as usize].store(true, Ordering::Relaxed);
            }
        }
    });
    // A personality is named by an unwind record or a CIE rather than by
    // a relocation of a subsection, and an undefined one is looked up at
    // run time under -undefined dynamic_lookup like any other import.
    let alive = |isec: u32| ctx.isecs[isec as usize].is_alive();
    let personalities = ctx
        .unwind_records
        .iter()
        .filter(|rec| alive(rec.isec))
        .filter_map(|rec| rec.personality())
        .chain(
            ctx.fdes
                .iter()
                .filter(|fde| alive(fde.isec))
                .filter_map(|fde| ctx.cies[fde.cie as usize].personality),
        );
    for id in personalities {
        referenced[id as usize].store(true, Ordering::Relaxed);
    }
    for &func in &ctx.init_offsets.init_funcs {
        if let InitFunc::Imported(id) = func {
            referenced[id as usize].store(true, Ordering::Relaxed);
        }
    }
    for id in
        crate::dead_strip::initial_undefines(ctx).chain(ctx.indirect_aliases.values().copied())
    {
        referenced[id as usize].store(true, Ordering::Relaxed);
    }
    referenced
}

/// -no_weak_imports and -weak_reference_mismatches error go through each
/// object's imports (see ObjectFile::import_references): -no_weak_imports
/// names each one an object references weakly, and
/// -weak_reference_mismatches error names the object that references
/// one otherwise than the objects before it did (where any strong
/// reference makes a strong one).
pub fn check_weak_imports<E: Target>(ctx: &Context<E>) {
    use crate::cmdline::WeakRefMismatches;
    let mismatches = ctx.args.weak_reference_mismatches == WeakRefMismatches::Error;
    if (!ctx.args.no_weak_imports && !mismatches) || ctx.args.relocatable {
        return;
    }
    let refs: Vec<Vec<(SymbolId, bool)>> = ctx
        .objs
        .par_iter()
        .map(|obj| match obj.is_reachable {
            true => obj.import_references(ctx),
            false => Vec::new(),
        })
        .collect();
    let mut weak_so_far: hashbrown::HashMap<SymbolId, bool> = hashbrown::HashMap::new();
    let (mut weak_found, mut mismatch_found) = (false, false);
    for (obj, refs) in ctx.objs.iter().zip(refs) {
        for (id, weak) in refs {
            let name = display(ctx.symbols[id].name());
            if weak && ctx.args.no_weak_imports {
                notice!(
                    "weak import of symbol '{name}' not supported because of option: -no_weak_imports"
                );
                weak_found = true;
            }
            let all_weak = weak_so_far.entry(id).or_insert(weak);
            if mismatches && *all_weak != weak {
                let kind = if weak { "weak" } else { "non-weak" };
                notice!(
                    "mismatching weak references for symbol: {name}, found {kind} import in {}",
                    obj.mf.name.display()
                );
                mismatch_found = true;
            }
            *all_weak &= weak;
        }
    }
    if weak_found {
        error!("weak imports not allowed");
    } else if mismatch_found {
        error!("weak import mismatches found");
    }
}

/// --print-dependencies prints, for every undefined symbol of every
/// object, which file's definition satisfied it - a line per edge:
/// "referencer<TAB>provider<TAB>u<TAB>symbol". Xcode's newer ld
/// grew this for build-graph auditing; it makes questions like "why
/// is this archive member in my binary" one grep.
pub fn print_dependencies<E: Target>(ctx: &Context<E>) {
    if !ctx.args.print_dependencies {
        return;
    }
    for (obj_idx, obj) in ctx.objs.iter().enumerate().filter(|(_, obj)| obj.is_reachable) {
        let r = obj.global_range();
        for (msym, &sym_id) in obj.mach_syms[r.clone()].iter().zip(&obj.symbols[r]) {
            if msym.is_stab() || msym.ty() != N_UNDF || msym.is_common() {
                continue;
            }
            let sym = &ctx.symbols[sym_id];
            let provider = match sym.file() {
                Some(FileId::Obj(idx)) => {
                    let idx = idx as usize;
                    if !ctx.objs[idx].is_reachable || idx == obj_idx {
                        continue;
                    }
                    ctx.objs[idx].mf.name.to_string_lossy()
                }
                Some(FileId::Dylib(idx)) if idx != u32::MAX => {
                    display(&ctx.dylibs[idx as usize].install_name)
                }
                _ => continue,
            };
            let line = format_args!(
                "{}\t{}\tu\t{}\n",
                obj.mf.name.display(),
                provider,
                display(sym.name())
            );
            let _ = std::io::Write::write_all(&mut std::io::stdout(), line.to_string().as_bytes());
        }
    }
}

/// -t lists the files the link read, once each, in the order read:
/// objects and stubs by the path they were found at, every member of an
/// archive as archive(member), and each library a stub re-exports (by
/// its install name if the stub inlines it).
pub fn print_trace<E: Target>(ctx: &Context<E>) {
    if !ctx.args.trace {
        return;
    }
    let mut seen = hashbrown::HashSet::new();
    let mut out = Vec::new();
    for name in ctx.traced_files.iter().filter(|name| seen.insert(*name)) {
        out.extend_from_slice(name);
        out.push(b'\n');
    }
    let _ = std::io::Write::write_all(&mut std::io::stdout(), &out);
}

/// -why_load reports, on stderr, what dragged each archive member into
/// the link, in input order: "'_symbol' caused load of
/// archive.a(member.o)", or the option that loads it whole, -force_load
/// (or -all_load, which says -force_load) or -ObjC. A bitcode member
/// LTO compiled counts, though no longer live.
pub fn print_why_load<E: Target>(ctx: &Context<E>) {
    if !ctx.args.why_load {
        return;
    }
    for (i, archive, loaded) in ctx.archive_members() {
        if !loaded {
            continue;
        }
        let file = ctx.objs[i].mf.name.display();
        match ctx.why_load.get(&i) {
            Some(name) => notice!("'{}' caused load of {file}", display(name)),
            None => {
                let option = if ctx.args.all_load || ctx.force_loaded.contains(&archive.name) {
                    "-force_load"
                } else {
                    "-ObjC"
                };
                notice!("{option} caused load of {file}");
            }
        }
    }
}

/// -trace_implicit_libraries prints on stdout the libraries the link
/// brings in on its own: each live object's auto-link hints, and each
/// library loaded as the re-export of another, with that library's
/// file. With -trace_implicit_library, only the lines about the
/// libraries whose names hold one of its names.
pub fn print_implicit_trace<E: Target>(ctx: &Context<E>) {
    let args = &ctx.args;
    if !args.trace_implicit_libraries && args.trace_implicit_library.is_empty() {
        return;
    }
    let traced = |name: &[u8]| {
        args.trace_implicit_libraries
            || args.trace_implicit_library.iter().any(|s| memchr::memmem::find(name, s).is_some())
    };
    let mut out = String::new();
    for obj in ctx.objs.iter().filter(|obj| obj.is_reachable) {
        for opt in &obj.linker_options {
            let (kind, name) = match opt.as_slice() {
                [flag, name] if flag.ends_with(b"framework") => ("framework", name.as_slice()),
                [lib] => match ["-hidden-l", "-needed-l", "-lazy-l", "-l"]
                    .iter()
                    .find_map(|prefix| lib.strip_prefix(prefix.as_bytes()))
                {
                    Some(name) => ("library", name),
                    None => continue,
                },
                _ => continue,
            };
            if traced(name) {
                let (name, file) = (display(name), obj.mf.name.display());
                out.push_str(&format!("auto-linking {kind} hint '{name}' from file '{file}'\n"));
            }
        }
    }
    // A library re-exported from a private location is merged into the
    // dylib re-exporting it; one from a public location is a dylib of
    // its own, unless the link names it itself.
    let mut seen = hashbrown::HashSet::new();
    for parent in &ctx.dylibs {
        let public = (parent.reexported.iter())
            .map(|edge| &ctx.dylibs[edge.dylib])
            .filter(|dylib| dylib.is_implicit)
            .map(|dylib| dylib.install_name.as_slice());
        let private = parent.merged_reexports.iter().map(Vec::as_slice);
        for name in private.chain(public) {
            if traced(name) && seen.insert(name) {
                let (name, file) = (display(name), parent.path.display());
                out.push_str(&format!("indirect library '{name}' from file '{file}'\n"));
            }
        }
    }
    let _ = std::io::Write::write_all(&mut std::io::stdout(), out.as_bytes());
}

/// -assert-weak-l and the like load a dylib weakly but leave its
/// imports as the references make them, where -weak-l makes them all
/// weak: the link is refused if one isn't weak, naming the first such
/// dylib, each symbol by name, and the files that refer to it strongly
/// from what the output keeps.
pub fn check_weak_assertions<E: Target>(ctx: &Context<E>) {
    let asserted = |id: SymbolId| match ctx.symbols[id].file() {
        Some(FileId::Dylib(d)) if d != u32::MAX => {
            let dylib = &ctx.dylibs[d as usize];
            (dylib.is_weak_asserted && !ctx.symbols[id].is_weak_ref()).then_some(dylib)
        }
        _ => None,
    };
    if !ctx.dylibs.iter().any(|d| d.is_weak_asserted) {
        return;
    }
    // The strong references, by the file making them.
    let refs: Vec<(SymbolId, u32)> = (0..ctx.isecs.len())
        .into_par_iter()
        .filter(|&i| {
            let isec = &ctx.isecs[i];
            isec.is_emitted()
        })
        .flat_map_iter(|i| {
            let file = ctx.isecs[i].file;
            let obj = &ctx.objs[file as usize];
            ctx.isecs[i].rels(obj).iter().filter_map(move |r| {
                let RelocTarget::Sym(idx) = r.target() else {
                    return None;
                };
                let id = obj.symbols[idx as usize];
                let strong = obj.mach_syms[idx as usize].desc.get() & N_WEAK_REF == 0;
                (strong && asserted(id).is_some()).then_some((id, file))
            })
        })
        .collect();
    let mut by_sym: std::collections::BTreeMap<&[u8], (SymbolId, std::collections::BTreeSet<u32>)> =
        Default::default();
    for (id, file) in refs {
        by_sym.entry(ctx.symbols[id].name()).or_insert((id, Default::default())).1.insert(file);
    }
    let Some(dylib) =
        by_sym.values().filter_map(|&(id, _)| asserted(id)).min_by_key(|d| d.dylib_idx)
    else {
        return;
    };
    let install_name = display(&dylib.install_name);
    let mut msg = format!(
        "Found non-weak-imported symbol(s) preventing {install_name} from being weak-linked:"
    );
    for (name, (id, files)) in &by_sym {
        if !std::ptr::eq(asserted(*id).unwrap(), dylib) {
            continue;
        }
        msg.push_str(&format!("\n  \"{}\" imported from:", display(name)));
        for &file in files {
            let file = ctx.objs[file as usize].mf.name.display();
            msg.push_str(&format!("\n      {file}"));
        }
    }
    error!("{msg}");
}

/// Warns about each dylib the command line links that nothing binds
/// to, under -warn_unused_dylibs, which a dylib bound for the dyld
/// shared cache gets by default (see Args::warn_unused_dylibs). A
/// -needed_* or -reexport_* library is linked on purpose, and
/// libSystem, libc++ and Foundation, which compiler drivers and project
/// templates link by habit, are let off - by the start of the install
/// name, so a simulator's shallow Foundation.framework/Foundation too
/// (and, as ld-prime has it, /usr/lib/libSystemX.dylib, but not
/// /usr/lib/libc++abi.dylib). ld-prime warns once the link has turned
/// out to be sound, before it warns of redundant re-exports and weak
/// exports.
pub fn warn_unused_dylibs<E: Target>(ctx: &Context<E>) {
    if !ctx.args.warn_unused_dylibs {
        return;
    }
    const EXEMPT: [&[u8]; 3] = [
        b"/usr/lib/libSystem",
        b"/usr/lib/libc++.",
        b"/System/Library/Frameworks/Foundation.framework/",
    ];
    let mut bound = vec![false; ctx.dylibs.len()];
    for sym in &ctx.symbols.syms {
        if let Some(FileId::Dylib(idx)) = sym.file()
            && idx != u32::MAX
        {
            bound[idx as usize] = true;
        }
    }
    for (i, dylib) in ctx.dylibs.iter().enumerate() {
        if !bound[i] && dylib.is_bundle_loader {
            warn!(
                "linking with bundle loader ({}) but not using any symbols from it",
                dylib.path.display()
            );
        } else if !bound[i]
            && !dylib.is_implicit
            && !dylib.is_autolinked
            && !dylib.is_needed
            && !dylib.is_reexported
            && !dylib.is_bundle_loader
            && !EXEMPT.iter().any(|prefix| dylib.install_name.starts_with(prefix))
        {
            warn!(
                "linking with ({}) but not using any symbols from it",
                display(&dylib.install_name)
            );
        }
    }
}

/// Makes the exports that moved from a weakly loaded dylib to an older
/// library weak imports, though the older one loads as its own imports
/// say: ld-prime weak-imports the 39 symbols iTerm2 binds to
/// libswiftNetwork, since Network loads weakly (its two direct imports
/// are weak), yet loads libswiftNetwork strongly.
fn weaken_moved_imports<E: Target>(ctx: &mut Context<E>) {
    for dylib in ctx.dylibs.iter().filter(|d| d.is_weak) {
        for (&name, &target) in &dylib.moved_exports {
            if let Some(id) = ctx.symbols.lookup(name)
                && ctx.symbols[id].file() == Some(FileId::Dylib(target as u32))
            {
                ctx.symbols[id].set_weak_ref(true);
            }
        }
    }
}

/// For each dylib with a load command that stands for a library exports
/// moved to (see add_moved_dylibs), the library of the link with its
/// install name and a load command too, which then speaks for both:
/// ld-prime binds AppKit's moved exports to libswiftAppKit 1.0.0 for
/// macOS 13, but to 2775.10.103 if -lswiftAppKit names the SDK's stub
/// as well, while an auto-link option's stub with nothing bound to it
/// has no load command and changes nothing. Failing that, the first one
/// with a load command that stands for the library too, exports of
/// another library having moved there at another version: SwiftUI's
/// load command is at DeveloperToolsSupport's version if exports of
/// both it and SwiftUICore that moved to SwiftUI bind, at SwiftUICore's
/// if only those of SwiftUICore do.
fn moved_dylib_twins<E: Target>(ctx: &Context<E>, used: &[bool]) -> Vec<Option<usize>> {
    use input_files::NameSource;
    let dylibs = &ctx.dylibs;
    let moved = |i: usize| dylibs[i].name_source == NameSource::Moved;
    let twin = |i: usize, moved_too: bool| {
        (0..dylibs.len()).find(|&j| {
            used[j] && moved(j) == moved_too && dylibs[j].install_name == dylibs[i].install_name
        })
    };
    (0..dylibs.len())
        .map(|i| {
            if !used[i] || !moved(i) {
                return None;
            }
            twin(i, false).or_else(|| twin(i, true).filter(|&j| j != i))
        })
        .collect()
}

/// Gives the dylibs their ordinals (and so their load commands) in the
/// order they were first named: where the command line or an auto-link
/// option names one, or else where the dylib that re-exports it, or that
/// its exports moved from ($ld$previous), was named. Returns them in
/// that order. A lazy dylib has none: its imports' desc names the
/// image itself (ordinal 0), as ld-prime writes it.
fn assign_dylib_ordinals<E: Target>(ctx: &mut Context<E>) -> Vec<usize> {
    for dylib in ctx.dylibs.iter_mut().filter(|d| d.is_lazy) {
        dylib.dylib_idx = 0;
    }
    let mut order: Vec<usize> = (0..ctx.dylibs.len())
        .filter(|&i| !ctx.dylibs[i].is_bundle_loader && !ctx.dylibs[i].is_lazy)
        .collect();
    order.sort_by_key(|&i| ctx.dylibs[i].named_at.unwrap_or(ctx.dylibs[i].priority));
    for (ordinal, &i) in order.iter().enumerate() {
        ctx.dylibs[i].dylib_idx = ordinal as i32 + 1;
    }
    order
}

/// Drops the dylibs no symbol binds to that the link may drop (any under
/// -dead_strip_dylibs, else those it brought in itself: auto-linked, or
/// loaded as another dylib's public re-export), makes those every
/// reference to which is weak load weakly, and gives the rest their
/// load commands' ordinals, by which bind records name them.
pub fn dead_strip_dylibs<E: Target>(ctx: &mut Context<E>) {
    // An auto-linked dylib is stripped even without -dead_strip_dylibs,
    // as ld64 treats its option as a hint: NetNewsWire's auto-link
    // options name 43 frameworks and Swift overlays nothing in it binds
    // to, and ld-prime lists none of them. (ld-prime ignores
    // MH_DEAD_STRIPPABLE_DYLIB, with which ld64 stripped a dylib too.)
    let strippable = |dylib: &input_files::DylibFile| {
        ctx.args.dead_strip_dylibs || dylib.is_autolinked || dylib.is_implicit
    };

    // libSystem stays whether or not anything binds to it: ld-prime
    // keeps it under -dead_strip_dylibs in an image that binds nothing
    // from it (dyld needs it to run anything), so a dylib exporting
    // only its own functions still lists it.
    let mut used = vec![false; ctx.dylibs.len()];
    for (i, dylib) in ctx.dylibs.iter().enumerate() {
        used[i] = dylib.is_needed
            || dylib.install_name == b"/usr/lib/libSystem.B.dylib"
            || !strippable(dylib) && (dylib.is_reexported || !dylib.exports_moved_away(ctx));
    }
    // A dylib every reference to which is a weak import loads weakly
    // (LC_LOAD_WEAK_DYLIB), as ld64 does: the Swift overlays a program
    // reaches only through their weak __swift_FORCE_LOAD_$_ symbols
    // come out weak, libswiftCore strong.
    let mut bound = vec![0u32; ctx.dylibs.len()];
    let mut weak = vec![0u32; ctx.dylibs.len()];
    for sym in &ctx.symbols.syms {
        if let Some(FileId::Dylib(idx)) = sym.file()
            && idx != u32::MAX
        {
            used[idx as usize] = true;
            if sym.is_used() {
                bound[idx as usize] += 1;
                weak[idx as usize] += sym.is_weak_ref() as u32;
            }
        }
    }
    let twins = moved_dylib_twins(ctx, &used);
    for (i, &twin) in twins.iter().enumerate() {
        if let Some(twin) = twin {
            used[i] = false;
            bound[twin] += bound[i];
            weak[twin] += weak[i];
        }
    }
    for (i, dylib) in ctx.dylibs.iter_mut().enumerate() {
        if bound[i] > 0 && weak[i] == bound[i] {
            dylib.is_weak = true;
        }
    }
    weaken_moved_imports(ctx);
    remove_unused_dylibs(ctx, &used, &twins);

    let order = assign_dylib_ordinals(ctx);
    // Only a dylib can have an upward dependency, one that depends on
    // it in turn: ld-prime loads the library as usual for anything else,
    // with a warning.
    if ctx.args.output_type != MH_DYLIB {
        for &i in &order {
            let dylib = &mut ctx.dylibs[i];
            if dylib.is_upward {
                let name = display(&dylib.install_name);
                warn!("ignoring upward dylib option for {name}");
                dylib.is_upward = false;
            }
        }
    }
}

/// Drops the dylibs not `used`, and points what refers to a dylib - a
/// symbol it defines, an export moved to it - at its new index, or at
/// its twin's if it has one (see moved_dylib_twins).
fn remove_unused_dylibs<E: Target>(ctx: &mut Context<E>, used: &[bool], twins: &[Option<usize>]) {
    if used.iter().all(|&keep| keep) {
        return;
    }

    let mut remap = vec![usize::MAX; ctx.dylibs.len()];
    let old = std::mem::take(&mut ctx.dylibs);
    for (i, dylib) in old.into_iter().enumerate() {
        if used[i] {
            remap[i] = ctx.dylibs.len();
            ctx.dylibs.push(dylib);
        }
    }
    for (i, &twin) in twins.iter().enumerate() {
        if let Some(twin) = twin {
            remap[i] = remap[twin];
        }
    }

    for sym in &mut ctx.symbols.syms {
        if let Some(FileId::Dylib(idx)) = sym.file()
            && idx != u32::MAX
        {
            sym.set_file(FileId::Dylib(remap[idx as usize] as u32));
        }
    }
    for dylib in &mut ctx.dylibs {
        for target in dylib.moved_exports.values_mut() {
            *target = remap[*target];
        }
    }
}

/// An image bound for the dyld shared cache may link only libraries
/// that are in it too, since the cache builder binds every dependency
/// inside the cache. ld-prime rejects the first dylib in load-command
/// order installed anywhere else (@rpath, /usr/local, /Library, ...);
/// one that -dead_strip_dylibs drops doesn't count.
pub fn check_shared_cache_deps<E: Target>(ctx: &Context<E>) {
    if !ctx.args.shared_region {
        return;
    }
    if let Some(dylib) = ctx
        .dylibs
        .iter()
        .filter(|d| !d.is_bundle_loader && !d.is_lazy)
        .filter(|d| !crate::cmdline::in_shared_cache_path(&d.install_name, ctx.args.platform))
        .min_by_key(|d| d.dylib_idx)
    {
        error!(
            "Shared cache eligible dylib cannot link to ineligible dylib '{}'.  Remove link to \
             ineligible dylib, fix its eligibility, or opt out of the shared cache using the \
             build setting 'LD_SHARED_CACHE_ELIGIBLE=NO' (or linker flag \
             '-not_for_dyld_shared_cache')",
            display(&dylib.install_name)
        );
    }
}

/// ld64 takes a dynamic image that would load no dylib at all for one
/// linked without libSystem by mistake (a stray -nostdlib) and refuses
/// it: an executable other than a -static one, or a dylib or bundle,
/// -static or not. Any dylib left after -dead_strip_dylibs, the bundle
/// loader included, will do, libSystem or not, but a lazy one, which
/// has no load command, won't. ld-prime does the same and, like ld64,
/// lets off libsystem_kernel, which libSystem is built on, and any link
/// with an exit-asm.o. Firmware has no libSystem to link.
pub fn check_libsystem_linked<E: Target>(ctx: &Context<E>) {
    if ctx.args.platform == crate::macho::PLATFORM_FIRMWARE {
        return;
    }
    let dynamic = match ctx.args.output_type {
        MH_EXECUTE => !ctx.args.static_link,
        MH_DYLIB | MH_BUNDLE => true,
        _ => false,
    };
    if !dynamic || ctx.dylibs.iter().any(|d| !d.is_lazy) {
        return;
    }
    let is_exit_asm = |obj: &input_files::ObjectFile| {
        memchr::memmem::find(path_bytes(&obj.mf.name), b"exit-asm.o").is_some()
    };
    if ctx.args.install_name.as_deref() == Some(b"/usr/lib/system/libsystem_kernel.dylib")
        || ctx.objs.iter().any(is_exit_asm)
    {
        return;
    }
    fatal!("dynamic executables or dylibs must link with libSystem.dylib");
}

/// Has the imports from the libraries this image re-exports from
/// locations that aren't public bind to the image itself, where there
/// are two or more such libraries, as ld64 and ld-prime do (see
/// DylibFile::binds_to_image). A public location is no such one under
/// -no_implicit_dylibs, as for the libraries a dylib re-exports (see
/// input_files::is_public_location).
pub fn bind_private_reexports_to_image<E: Target>(ctx: &mut Context<E>) {
    let no_implicit = ctx.args.no_implicit_dylibs;
    let private = |d: &input_files::DylibFile| {
        d.is_reexported && (no_implicit || !input_files::is_public_location(&d.install_name))
    };
    if ctx.dylibs.iter().filter(|d| private(d)).count() >= 2 {
        for dylib in ctx.dylibs.iter_mut().filter(|d| private(d)) {
            dylib.binds_to_image = true;
        }
    }
}

/// Sets the address-taken bit of every subsection whose address the
/// image may observe, which identical code folding must then keep
/// apart - mold's --icf=safe. Mach-O objects carry no address
/// significance table, so, as mold infers it without one, anything but
/// a branch takes the address of what it refers to: an adrp/add pair,
/// a GOT load, a pointer or a difference in data. ld-prime counts only
/// the references the output keeps, after dead stripping. An exported
/// symbol's address is observable by any image that imports it.
pub fn compute_address_significance<E: Target>(ctx: &mut Context<E>) {
    let ctx_ref: &Context<E> = ctx;
    ctx_ref.isecs.par_iter().filter(|isec| isec.is_emitted()).for_each(|isec| {
        let file = &ctx_ref.objs[isec.file as usize];
        for r in isec.rels(file) {
            if !r.is_func_call::<E>()
                && let Some(dst) = r.subsec(ctx_ref, file)
            {
                ctx_ref.isecs[ctx_ref.isecs.resolve(dst)].set_address_taken();
            }
        }
    });

    ctx_ref.symbols.syms.par_iter().for_each(|sym| {
        if matches!(sym.file(), Some(FileId::Obj(_)))
            && sym.is_extern()
            && !sym.is_private_extern()
            && let Some(isec) = sym.input_section()
        {
            ctx_ref.isecs[ctx_ref.isecs.resolve(isec as usize)].set_address_taken();
        }
    });
}

/// Decides which symbols need a stub or a GOT slot, from how relocations
/// refer to them, and creates them. Only the relocations of subsections
/// the output keeps count: not those of a copy merged into another, such
/// as a losing weak definition. Swift's symbolic type references are
/// weak, and the copy in the object defining the type refers to its
/// descriptor directly while every other object's goes through a GOT
/// slot.
pub fn scan_relocations<E: Target>(ctx: &mut Context<E>) {
    // Scan relocations to find the symbols that need stubs or GOT slots.
    {
        let ctx_ref: &Context<E> = ctx;
        ctx_ref.isecs.par_iter().for_each(|isec| {
            if isec.is_emitted() {
                E::scan_relocations(ctx_ref, isec);
            }
        });

        // Personality functions are referenced from __unwind_info, and
        // from __eh_frame's CIEs, through the GOT.
        let unwind = ctx_ref.unwind_records.par_iter().filter_map(|rec| rec.personality());
        let cies =
            ctx_ref.fdes.par_iter().filter_map(|fde| ctx_ref.cies[fde.cie as usize].personality);
        unwind.chain(cies).for_each(|id| ctx_ref.symbols[id].add_flags(NEEDS_FUNCTION_GOT));
    }
    // Exit if a thread-local was referred to as regular data, or the
    // reverse.
    mold_common::error::checkpoint();

    // Create stubs and GOT slots in the order of their definitions.
    for id in symbols_in_file_order(ctx, |id| ctx.symbols[id].flags() != 0) {
        let flags = ctx.symbols[id].flags();
        if flags & NEEDS_GOT != 0 {
            chunks::got::add_got_symbol(ctx, id);
        }
        if flags & NEEDS_FUNCTION_GOT != 0 {
            chunks::got::add_function_got_symbol(ctx, id);
        }
        if flags & NEEDS_STUB != 0 {
            chunks::stubs::add_symbol(ctx, id);
        }
        ctx.symbols[id].clear_flags();
    }
}

/// Settles which stubs jump through a lazy pointer (and so have a stub
/// helper entry), once the stubs are made: scan_relocations', in the
/// order of the files that own the symbols, then the ones the passes
/// after it make.
pub fn finish_stubs<E: Target>(ctx: &mut Context<E>) {
    let stubs = &ctx.stubs.symbols;
    let lazy = |id: SymbolId| !ctx.symbols[id].binds_weak_lookup(ctx);
    let lazy_stubs: Vec<u32> = match ctx.args.lazy_binding {
        true => (0..stubs.len() as u32).filter(|&i| lazy(stubs[i as usize])).collect(),
        false => Vec::new(),
    };
    ctx.stubs.lazy = lazy_stubs;
}

/// Bins the input sections into output sections, after the mach
/// header: assigns each input section to its output section (see
/// assign_input_sections), puts the records the linker rewrote in
/// place of input subsections where those were, and places the input
/// sections of -sectcreate. `moves` are the symbol moves (see
/// symbol_moves::find_moves).
pub fn create_output_sections<E: Target>(
    ctx: &mut Context<E>,
    moves: &hashbrown::HashMap<u32, Move>,
) {
    ctx.chunks.push(ChunkId::MachHeader);
    let text = text_section_name(ctx);
    assign_input_sections(ctx, text, moves);
    place_replacing_blobs(ctx, text, moves);
    place_sectcreate_inputs(ctx);
}

/// The name of a final image's __text section: it moves
/// with -text_exec like the code, and -rename_section and
/// -rename_segment rename it like any section - but -rename_segment
/// __TEXT leaves it with the mach header.
fn text_section_name<E: Target>(ctx: &Context<E>) -> SectionName {
    let (seg, sect) =
        SectionMap::final_link(ctx).builtin_name((b"__TEXT", b"__text"), S_ATTR_PURE_INSTRUCTIONS);
    let is_renamed = ctx.args.rename_sections.iter().any(|(s, t, _, _)| s == seg && t == sect);
    if seg == b"__TEXT" && !is_renamed {
        (header_segment(ctx), sect)
    } else {
        renamed(&ctx.args, (seg, sect))
    }
}

/// The segment of the mach header: __TEXT, which -rename_segment
/// moves only in a -static image. A dynamic image's header stays in
/// __TEXT, where dyld looks for it.
fn header_segment<E: Target>(ctx: &Context<E>) -> &'static [u8] {
    if ctx.args.static_link { renamed_segment(&ctx.args, b"__TEXT") } else { b"__TEXT" }
}

/// An output section's name: (segment, section).
pub(crate) type SectionName = (&'static [u8], &'static [u8]);

/// The output section an input section with `flags` lands in, and the
/// name its flags follow; None for one the link consumes or drops.
/// `args` gives -rename_section and -rename_segment.
///
/// The __LLVM segment (bitcode, __swift_modhash, __cmdline, __asm) is
/// copied into no output, and __objc_clsrolist, a compiler-to-linker
/// list of the class_ro_t records of generic Swift classes (nothing
/// references it), into no image. ld-prime names the rest in three
/// steps. Its own moves come first (see SectionMap::builtin_name), so
/// -rename_section matches __DATA_CONST,__const, not __DATA,__const;
/// then -rename_section and -rename_segment rename that name (see
/// SectionMap::renamed for __interpose's move, which comes last); and a
/// section the renames leave in place then merges as in ld64 -
/// __StaticInit into __text, the fixed-size literal pools
/// (__literal4/8/16, already merged per element) into __const - under
/// that section's renamed name: a section renamed __literal8 is not one
/// of the pools.
/// The flags follow the name before the renames: a renamed
/// __objc_classlist is still a list the runtime scans, a renamed
/// __literal8 still a literal pool. A -r output keeps every section
/// as it came, but for the renames.
fn output_section_for(
    args: &crate::cmdline::Args,
    map: SectionMap,
    segname: &[u8],
    sectname: &[u8],
    flags: u32,
) -> Option<(SectionName, SectionName)> {
    if segname == b"__LLVM" {
        return None;
    }
    let name = map.zero_fill_name((static_name(segname), static_name(sectname)), flags);
    if map.relocatable {
        return Some((renamed(args, name), name));
    }
    if name == (b"__DATA", b"__objc_clsrolist") {
        return None;
    }
    let mut name = map.builtin_name(name, flags);
    if map.auth_segments
        && segname == b"__DATA"
        && (map.has_auth_reloc || AUTH_SECTIONS.contains(&sectname))
    {
        name.0 = if name.0 == b"__DATA_CONST" { b"__AUTH_CONST" } else { b"__AUTH" };
    }
    let out = map.renamed(args, name);
    Some(match merged_name(name) {
        Some(merged) if out == name => (renamed(args, merged), merged),
        _ => (out, name),
    })
}

/// The section a final link merges a __TEXT section into, like ld64:
/// __StaticInit joins __text, and the literal pools join __const.
fn merged_name(name: (&[u8], &[u8])) -> Option<SectionName> {
    match name {
        (b"__TEXT", b"__StaticInit") => Some((b"__TEXT", b"__text")),
        (b"__TEXT", b"__literal4" | b"__literal8" | b"__literal16") => {
            Some((b"__TEXT", b"__const"))
        }
        _ => None,
    }
}

/// Applies -rename_section and then -rename_segment to a section's
/// name, as ld-prime does: the first -rename_section naming the
/// section renames it, and the first -rename_segment naming the
/// resulting segment then moves it - after a -rename_section too, so
/// a section renamed into a renamed segment moves on. Neither applies
/// twice: -rename_section chains A to B and B to C take A to B.
pub(crate) fn renamed(args: &crate::cmdline::Args, name: SectionName) -> SectionName {
    let (seg, sect) = section_renamed(args, name);
    (renamed_segment(args, seg), sect)
}

/// The name -rename_section gives a section (see renamed).
fn section_renamed(args: &crate::cmdline::Args, name: SectionName) -> SectionName {
    let (seg, sect) = name;
    match args.rename_sections.iter().find(|(s, t, _, _)| s == seg && t == sect) {
        Some((_, _, s, t)) => (static_name(s), static_name(t)),
        None => name,
    }
}

/// The segment -rename_segment moves a segment's sections to.
fn renamed_segment(args: &crate::cmdline::Args, seg: &'static [u8]) -> &'static [u8] {
    match args.rename_segments.iter().find(|(old, _)| old == seg) {
        Some((_, new)) => static_name(new),
        None => seg,
    }
}

/// A section or segment name that lives as long as the output's
/// headers: the usual segment names are literals, and the rest are
/// leaked (the callers name each distinct section once).
fn static_name(name: &[u8]) -> &'static [u8] {
    match name {
        b"__TEXT" => b"__TEXT",
        b"__DATA_CONST" => b"__DATA_CONST",
        b"__DATA" => b"__DATA",
        _ => mold_common::mem::leak_bytes(name.to_vec()),
    }
}

/// What decides where output_section_for puts an input section.
#[derive(Clone, Copy)]
struct SectionMap {
    relocatable: bool,
    data_const: bool,
    objc_const_refs: bool,
    const_interpose: bool,
    const_selrefs: bool,
    shared_region: bool,
    auth_segments: bool,
    has_auth_reloc: bool,
    relative_methods: bool,
    text_exec: bool,
    merge_zero_fill: bool,
}

impl SectionMap {
    /// The name ld-prime gives an input section of a final image, with
    /// the section's `flags`, before -rename_section and
    /// -rename_segment: with -text_exec (an arm64 kext) every section
    /// of code - pure instructions, in any segment - moves into
    /// __TEXT_EXEC,__text, and data that needs no writes after fixups
    /// to __DATA_CONST - as do the non-lazy symbol pointers and the
    /// initializer and terminator lists of a __DATA section of any
    /// name, which ld-prime knows by their types (see
    /// output_section_flags).
    fn builtin_name(self, name: SectionName, flags: u32) -> SectionName {
        if self.text_exec && flags & S_ATTR_PURE_INSTRUCTIONS != 0 {
            return (b"__TEXT_EXEC", b"__text");
        }
        if !is_standard_section(name.0, name.1, flags) {
            let is_const = matches!(
                flags & SECTION_TYPE,
                S_NON_LAZY_SYMBOL_POINTERS | S_MOD_INIT_FUNC_POINTERS | S_MOD_TERM_FUNC_POINTERS
            );
            if name.0 == b"__DATA" && is_const && self.data_const {
                return (b"__DATA_CONST", name.1);
            }
            return name;
        }
        self.const_name(name)
    }

    /// A standard __DATA section's name in a final image when it needs
    /// no writes after dyld's fixups: the same section in __DATA_CONST,
    /// unless -no_data_const - in the shared region, where dyld fixes
    /// them up for good, the Objective-C runtime's class data too; and
    /// the selector references as Args::const_selrefs says. ld-prime
    /// treats this move as a renaming, which boundary symbols follow as
    /// well (unlike -text_exec's: section$start$__TEXT$__text stays in
    /// __TEXT).
    fn const_name(self, name: SectionName) -> SectionName {
        let (seg, sect) = name;
        let is_const = match sect {
            b"__objc_classrefs" | b"__objc_protorefs" | b"__objc_superrefs" => self.objc_const_refs,
            b"__objc_selrefs" => self.const_selrefs,
            // Unless it holds absolute method lists, which the runtime
            // sorts in place.
            b"__objc_const" => self.shared_region && self.relative_methods,
            _ => DATA_CONST_SECTIONS.contains(&sect),
        };
        if seg == b"__DATA" && self.data_const && is_const { (b"__DATA_CONST", sect) } else { name }
    }

    /// The name a symbol move (see symbol_moves) gives a subsection of
    /// the input section `seg`,`sect` with `flags`, before
    /// -rename_section and -rename_segment rename it, and the name its
    /// flags follow: -move_to_rw_segment and -move_to_ro_segment move
    /// it, before ld-prime's own moves (which then don't apply), to the
    /// section of its name in their segment; -dirty_data_list after
    /// those, out of __DATA alone (None for a section elsewhere), to
    /// __DATA_DIRTY.
    fn moved_name(
        self,
        m: Move,
        seg: &[u8],
        sect: &[u8],
        flags: u32,
    ) -> Option<(SectionName, SectionName)> {
        let name = self.zero_fill_name((static_name(seg), static_name(sect)), flags);
        let from = match m.option {
            MoveOption::Rw | MoveOption::Ro => name,
            MoveOption::Dirty => self.builtin_name(name, flags),
        };
        if m.option == MoveOption::Dirty && from.0 != b"__DATA" {
            return None;
        }
        Some(((m.segment, from.1), from))
    }

    /// The name of a section with the type in `flags` under
    /// -merge_zero_fill_sections, which merges every zero-fill section
    /// of a segment into its __zerofill, in a final image and a -r
    /// output alike, before any rename. (ld-prime merges the
    /// thread-local ones too, and then crashes laying out the
    /// thread-local template.)
    fn zero_fill_name(self, name: SectionName, flags: u32) -> SectionName {
        if self.merge_zero_fill && matches!(flags & SECTION_TYPE, S_ZEROFILL | S_GB_ZEROFILL) {
            (name.0, b"__zerofill")
        } else {
            name
        }
    }

    /// The section a section$start$ or section$end$ symbol names: the
    /// one an input section of that name lands in - or, for a pointer
    /// section only the linker makes, where ld-prime puts it: its GOTs
    /// in __DATA_CONST and, in the shared region, its lazy pointers
    /// too. (An input section of one of those names is data like any
    /// other to ld-prime, which rejects one typed as pointers.)
    fn boundary_name(self, name: SectionName) -> SectionName {
        let is_const = match name {
            (b"__DATA", b"__auth_got" | b"__weak_got" | b"__weak_auth_got") => true,
            (b"__DATA", b"__la_symbol_ptr" | b"__lazy_load_got") => self.shared_region,
            _ => false,
        };
        if self.data_const && is_const { (b"__DATA_CONST", name.1) } else { self.const_name(name) }
    }

    /// A final image's section name after -rename_section and
    /// -rename_segment (see renamed). ld-prime moves the interposing
    /// tuples to __DATA_CONST (see interpose_is_const) in place of a
    /// -rename_section: one naming __DATA,__interpose keeps the section
    /// out of __DATA_CONST, one naming __DATA_CONST,__interpose never
    /// applies, and -rename_segment moves the section on from there.
    /// The move takes any section of that name, -sectcreate's too, but
    /// not one a -rename_section gives the name.
    fn renamed(self, args: &crate::cmdline::Args, name: SectionName) -> SectionName {
        let (seg, sect) = self.renamed_section(args, name);
        (renamed_segment(args, seg), sect)
    }

    /// renamed but for -rename_segment.
    fn renamed_section(self, args: &crate::cmdline::Args, name: SectionName) -> SectionName {
        let is_renamed = args.rename_sections.iter().any(|(s, t, _, _)| s == name.0 && t == name.1);
        if name == (b"__DATA", b"__interpose") && self.const_interpose && !is_renamed {
            return (b"__DATA_CONST", name.1);
        }
        section_renamed(args, name)
    }

    fn new<E: Target>(ctx: &Context<E>) -> Self {
        Self {
            relocatable: ctx.args.relocatable,
            data_const: ctx.args.data_const,
            objc_const_refs: objc_refs_are_const(ctx),
            const_interpose: interpose_is_const(ctx),
            const_selrefs: ctx.args.const_selrefs,
            shared_region: ctx.args.shared_region,
            auth_segments: ctx.use_auth_segments(),
            has_auth_reloc: false,
            relative_methods: ctx.args.objc_relative_method_lists,
            text_exec: ctx.args.text_exec,
            merge_zero_fill: ctx.args.merge_zero_fill_sections,
        }
    }

    /// A final link's mapping, for the records the linker synthesizes.
    fn final_link<E: Target>(ctx: &Context<E>) -> Self {
        Self { relocatable: false, ..Self::new(ctx) }
    }
}

/// The arm64e shared cache keeps these sections in __AUTH or
/// __AUTH_CONST in full, including the entire thread-local template.
/// Other data moves only for subsections with signed pointers.
const AUTH_SECTIONS: &[&[u8]] = &[
    b"__auth_ptr",
    b"__objc_const",
    b"__objc_data",
    b"__thread_vars",
    b"__thread_data",
    b"__thread_bss",
];

/// Sections a final link places in __DATA_CONST: data that needs no
/// writes after dyld's fixups. ld-prime's list - signed pointers
/// (__auth_ptr), CF and ObjC constant objects, the ObjC lists and the
/// initializer lists - but for the ones only a condition moves (see
/// SectionMap::const_name). A section not on it, such as
/// __objc_boolobj, stays in __DATA.
const DATA_CONST_SECTIONS: &[&[u8]] = &[
    b"__auth_ptr",
    b"__cfstring",
    b"__const",
    b"__const_cfobj2",
    b"__got",
    b"__mod_init_func",
    b"__mod_term_func",
    b"__objc_arraydata",
    b"__objc_arrayobj",
    b"__objc_dateobj",
    b"__objc_dictobj",
    b"__objc_doubleobj",
    b"__objc_floatobj",
    b"__objc_intobj",
    b"__objc_catlist",
    b"__objc_catlist2",
    b"__objc_classlist",
    b"__objc_imageinfo",
    b"__objc_nlcatlist",
    b"__objc_nlclslist",
    b"__objc_protolist",
];

/// Class, protocol and superclass references are written by the
/// Objective-C runtime on older systems, so they stay in __DATA unless
/// the deployment target is macOS 14.4, iOS 17.4, visionOS 1.1 or
/// later, where ld-prime moves them to __DATA_CONST (dyld fixes them up
/// there; from the next releases on most class references fold into
/// __got, see objc::fold_objc_classrefs).
fn objc_refs_are_const<E: Target>(ctx: &Context<E>) -> bool {
    ctx.args.targets(&crate::cmdline::VERSION_2024_SPRING)
}

/// dyld reads an image's interposing tuples (__DATA,__interpose) but
/// never writes them, so from macOS 15, iOS 18 and visionOS 2 on
/// ld-prime makes them read-only after fixups in any image dyld loads:
/// they go to __DATA_CONST, even with -no_data_const. (A -r output, no
/// image, keeps a -sectcreate __DATA,__interpose in __DATA.)
fn interpose_is_const<E: Target>(ctx: &Context<E>) -> bool {
    !ctx.args.relocatable
        && ctx.args.targets(&crate::cmdline::VERSION_2024_FALL)
        && !ctx.args.without_dyld()
}

/// The flags an output section carries, from the flags ld-prime reads
/// its first member as having (see input_section_flags). A final image
/// keeps only the section types its readers act on - zero fill
/// (S_GB_ZEROFILL is plain zero fill there), strings and literals,
/// initializer and terminator lists, the thread-local kinds, DOF, if
/// bare, and non-lazy symbol pointers, a GOT of the input's whose slots
/// the indirect symbol table names (see indirect_symtab) - and makes
/// the rest regular: coalesced data, and the lazy pointers, stubs,
/// interposing tuples and init offsets only the linker makes in an
/// image. Of the attributes it keeps only that code (a regular or
/// coalesced section of pure instructions) is instructions, which
/// debuggers and disassemblers read: no_dead_strip, live_support,
/// strip_static_syms and no_toc direct the linker, and
/// some_instructions alone is but the assembler's note that it
/// emitted an instruction into the section. A -r output is input to
/// another link, so ld-prime copies the type and attributes verbatim,
/// but for superclass and protocol references of the literal-pointer
/// type, which take the flags of the standard section of their name -
/// and mold makes __DATA,__got regular data there, its relocations
/// kept: a __got of non-lazy pointers needs the indirect symbol table
/// to name its slots, and an object that has one is refused as input
/// (ld-prime writes one, dropping the relocations), while a regular
/// __got is GOT slots to either linker all the same.
fn output_section_flags(segname: &[u8], sectname: &[u8], input: u32, relocatable: bool) -> u32 {
    if relocatable {
        if (segname, sectname) == (b"__DATA", b"__got") {
            return input & !SECTION_TYPE;
        }
        return match standard_section_flags(segname, sectname) {
            Some(table)
                if input & SECTION_TYPE == S_LITERAL_POINTERS
                    && is_class_or_protocol_ref_name(sectname) =>
            {
                table
            }
            _ => input,
        };
    }
    let ty = match input & SECTION_TYPE {
        S_GB_ZEROFILL => S_ZEROFILL,
        ty @ (S_ZEROFILL
        | S_CSTRING_LITERALS
        | S_4BYTE_LITERALS
        | S_8BYTE_LITERALS
        | S_16BYTE_LITERALS
        | S_MOD_INIT_FUNC_POINTERS
        | S_MOD_TERM_FUNC_POINTERS
        | S_NON_LAZY_SYMBOL_POINTERS
        | S_THREAD_LOCAL_REGULAR
        | S_THREAD_LOCAL_ZEROFILL
        | S_THREAD_LOCAL_VARIABLES) => ty,
        S_DTRACE_DOF if input == S_DTRACE_DOF => S_DTRACE_DOF,
        _ => S_REGULAR,
    };
    let is_code = input & S_ATTR_PURE_INSTRUCTIONS != 0
        && matches!(input & SECTION_TYPE, S_REGULAR | S_COALESCED);
    if is_code { ty | S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS } else { ty }
}

/// Whether ld-prime places an input section of a standard name (see
/// standard_section_flags) as that standard section: one of the
/// table's type, or of any type for the Objective-C runtime's sections
/// and __got, which it knows by name. Only such a section moves to
/// __DATA_CONST in a final image; any other, such as a __mod_init_func
/// assembled without its type, stays where data of its name goes.
fn is_standard_section(segname: &[u8], sectname: &[u8], flags: u32) -> bool {
    let Some(table) = standard_section_flags(segname, sectname) else {
        return false;
    };
    table & SECTION_TYPE == flags & SECTION_TYPE
        || sectname.starts_with(b"__objc_")
        || (segname, sectname) == (b"__DATA", b"__got")
}

/// The flags ld-prime reads an input section as having, from its
/// canonical ones (see canonical_section_flags): those its table holds
/// for the section's name (see standard_section_flags) if the section
/// has the table's type - a __TEXT,__const or __DATA,__data an
/// assembler nop landed in is plain data again, a regular __text
/// code - and its own otherwise (a regular __cstring holds no literals
/// to merge).
fn input_section_flags(segname: &[u8], sectname: &[u8], flags: u32) -> u32 {
    match standard_section_flags(segname, sectname) {
        Some(table) if table & SECTION_TYPE == flags & SECTION_TYPE => table,
        _ => flags,
    }
}

/// Appends each live input section to its output section (see
/// output_section_for) in input order - a subsection a symbol move
/// takes to another segment to the section that names (see
/// SectionMap::moved_name) - creating the output sections in the order
/// their first members come, and drops the sections the link consumes.
/// A final image's sections that renames made of zero-fill and
/// file-backed members alike are then settled.
///
/// The members are found in parallel and gathered by block of the arena
/// (see group_input_sections), and then, as in mold's
/// create_output_sections, each output section's groups are concatenated
/// in input order. mold sorts its sections by name; here they are made
/// in the order of their first members, as ld-prime orders them, which
/// a -r output keeps.
fn assign_input_sections<E: Target>(
    ctx: &mut Context<E>,
    text: SectionName,
    moves: &hashbrown::HashMap<u32, Move>,
) {
    let (block_groups, table) = group_input_sections(ctx, moves);

    // Transpose only the groups that exist, retaining input order.
    let mut grouped: Vec<Vec<&OutputSectionFileMembers>> =
        (0..table.fill_kinds.len()).map(|_| Vec::new()).collect();
    for groups in &block_groups {
        for (section, members) in groups {
            grouped[*section].push(members);
        }
    }

    // Make the output sections in the order their first members come,
    // each with the flags and the move of its first member (see
    // add_output_section_for).
    let mut order: Vec<usize> = (0..grouped.len()).collect();
    order.sort_by_key(|&section| grouped[section][0].members[0]);
    let mut ids = vec![OutputSectionId::new(0); grouped.len()];
    for section in order {
        let first = grouped[section][0];
        let isec = &ctx.isecs[first.members[0]];
        let hdr = *isec.hdr(&ctx.objs[isec.file as usize]);
        ids[section] = add_output_section_for(ctx, &hdr, text, first.dest);
        ctx.output_section_mut(ids[section]).has_tlv_data = table.has_tlv_data[section];
    }

    // Copy large member vectors in parallel, as well as flattening
    // different output sections in parallel.
    let flattened: Vec<(OutputSectionId, Vec<InputSectionId>, u8)> = grouped
        .into_par_iter()
        .enumerate()
        .map(|(section, parts)| {
            let n = parts.iter().map(|g| g.members.len()).sum();
            let mut members = vec![0; n];
            let mut rest = members.as_mut_slice();
            let mut slices = Vec::with_capacity(parts.len());
            for g in &parts {
                slices.push(rest.split_off_mut(..g.members.len()).unwrap());
            }
            parts.par_iter().zip(slices).for_each(|(g, slice)| {
                slice.copy_from_slice(&g.members);
            });
            let p2align = parts.iter().map(|g| g.p2align).max().unwrap_or(0);
            (ids[section], members, p2align)
        })
        .collect();
    for (id, members, p2align) in flattened {
        let osec = ctx.output_section_mut(id);
        osec.members = members;
        osec.hdr.p2align = osec.hdr.p2align.max(p2align as u32);
    }

    // Point the members at their output sections, a block at a time.
    ctx.isecs.par_chunks_mut(BLOCK).zip(&block_groups).for_each(|(isecs, groups)| {
        for (section, group) in groups {
            for &i in &group.members {
                isecs[i as usize % BLOCK].set_output_section(ChunkId::Output(ids[*section]));
            }
        }
    });

    if !ctx.args.relocatable {
        let mut fill_kinds = vec![0; ctx.output_sections.len()];
        for (section, &kinds) in table.fill_kinds.iter().enumerate() {
            fill_kinds[ids[section].index()] = kinds;
        }
        resolve_zerofill_conflicts(ctx, &fill_kinds);
    }
}

/// The input sections group_input_sections hands each job: blocks of
/// the arena take the place of mold's files, as the subsections of all
/// the files are in one arena.
const BLOCK: usize = 4096;

/// Finds the output section of each live input section in parallel, as
/// mold's create_output_sections does, through a cache per worker and a
/// table shared by all (see OutputSectionTable), where the output
/// sections are numbered as the workers come to them. Returns the
/// table, and each block's members by output section, in input order;
/// drops the input sections the link consumes.
fn group_input_sections<E: Target>(
    ctx: &mut Context<E>,
    moves: &hashbrown::HashMap<u32, Move>,
) -> (Vec<Vec<(usize, OutputSectionFileMembers)>>, OutputSectionTable) {
    let map = SectionMap::new(ctx);

    // Keep a cache per worker so it is reused across Rayon jobs. Each
    // mutex is locked once per block, without contention between workers.
    let shared = Mutex::new(OutputSectionTable::default());
    let caches = WorkerLocal::new(WorkerCache::default);

    let Context { isecs, objs, args, .. } = ctx;
    let block_groups = isecs
        .par_chunks_mut(BLOCK)
        .enumerate()
        .map(|(block, isecs)| {
            let mut groups: Vec<(usize, OutputSectionFileMembers)> = Vec::new();
            let mut cache = caches.get();
            // The subsections of an input section are contiguous in the
            // arena and usually go to the same output section. Cache
            // the last group to save millions of lookups on a debug
            // link. A symbol move or a signed pointer can change it.
            let mut last = None;
            for (i, isec) in (block * BLOCK..).zip(isecs) {
                if !isec.is_emitted() || isec.is_placed() {
                    continue;
                }
                let mut map = map;
                if map.auth_segments {
                    let file = &objs[isec.file as usize];
                    map.has_auth_reloc = isec.hdr(file).segname_is(b"__DATA")
                        && isec.rels(file).iter().any(E::is_authrel);
                }
                let sec = (isec.file, isec.shndx, map.has_auth_reloc);
                let mv = moves.get(&(i as u32)).copied();
                let group = match last {
                    Some((last_sec, group)) if last_sec == sec && mv.is_none() => group,
                    _ => {
                        let hdr = isec.hdr(&objs[isec.file as usize]);
                        let key = output_section_key(hdr, mv, map.has_auth_reloc);
                        let section = *cache
                            .sections
                            .entry(key)
                            .or_insert_with(|| shared.lock().unwrap().get(args, map, hdr, mv, key));
                        let group = section
                            .map(|(section, dest)| cache.group(&mut groups, block, section, dest));
                        if mv.is_none() {
                            last = Some((sec, group));
                        }
                        group
                    }
                };
                let Some(group) = group else {
                    // Consumed by the link: no output section.
                    isec.kill();
                    continue;
                };
                let group = &mut groups[group].1;
                group.members.push(i as u32);
                group.p2align = group.p2align.max(isec.p2align);
            }
            groups
        })
        .collect();
    drop(caches);
    (block_groups, shared.into_inner().unwrap())
}

/// What decides an input section's output section: the raw 16-byte
/// names, so that the hot loop does no allocation, the flags, which say
/// whether -text_exec moves it and whether it is the standard section of
/// its name (see is_standard_section), whether it needs signing in
/// the shared cache, and the move of a moved subsection.
type OutputSectionKey = ([u8; 16], [u8; 16], u32, bool, Option<(MoveOption, &'static [u8])>);

/// The key of the input sections with header `hdr` whose subsections
/// the symbol move `mv` takes, if one does (mold's output_section_key).
fn output_section_key(hdr: &MachSection, mv: Option<Move>, auth: bool) -> OutputSectionKey {
    (hdr.segname, hdr.sectname, hdr.flags.get(), auth, mv.map(|m| (m.option, m.segment)))
}

/// A worker's cache (mold's CachedOutputSection, in two parts, as
/// several keys can lead to one output section): the output section
/// each key leads to, as numbered in OutputSectionTable, and where its
/// input sections go (None for those the link consumes); and for each
/// output section, the block whose members the worker last gathered and
/// its group there.
#[derive(Default)]
struct WorkerCache {
    sections: hashbrown::HashMap<OutputSectionKey, Option<(usize, Destination)>>,
    groups: Vec<Option<(usize, usize)>>,
}

impl WorkerCache {
    /// The group among `groups` of block `block`'s members of output
    /// section `section`, made for the first of them, which goes to
    /// `dest`.
    fn group(
        &mut self,
        groups: &mut Vec<(usize, OutputSectionFileMembers)>,
        block: usize,
        section: usize,
        dest: Destination,
    ) -> usize {
        if self.groups.len() <= section {
            self.groups.resize(section + 1, None);
        }
        if let Some((b, group)) = self.groups[section]
            && b == block
        {
            return group;
        }
        groups.push((section, OutputSectionFileMembers::new(dest)));
        self.groups[section] = Some((block, groups.len() - 1));
        groups.len() - 1
    }
}

/// A block's members of an output section, in input order, with the
/// largest alignment among them and where the first of them goes (mold's
/// OutputSectionFileMembers).
struct OutputSectionFileMembers {
    members: Vec<InputSectionId>,
    p2align: u8,
    dest: Destination,
}

impl OutputSectionFileMembers {
    fn new(dest: Destination) -> Self {
        Self { members: Vec::new(), p2align: 0, dest }
    }
}

/// The output sections the input sections go to, as the workers of
/// group_input_sections find them (mold's OutputSectionShared): by key,
/// then by their (possibly renamed) names, as several keys can land in
/// one output section. They are numbered as found; assign_input_sections
/// makes them in the order of their first members.
#[derive(Default)]
struct OutputSectionTable {
    by_key: hashbrown::HashMap<OutputSectionKey, Option<(usize, Destination)>>,
    by_name: hashbrown::HashMap<SectionName, usize>,
    /// Whether each output section has zero-fill (bit 0) and
    /// file-backed (bit 1) input sections; renames can mix them.
    fill_kinds: Vec<u8>,
    /// Whether each output section has thread-local input sections.
    has_tlv_data: Vec<bool>,
}

impl OutputSectionTable {
    /// The output section, and where the input sections go (see
    /// destination), of the input sections with header `hdr` whose
    /// subsections the symbol move `mv` takes, if one does; None for
    /// those the link consumes.
    fn get(
        &mut self,
        args: &crate::cmdline::Args,
        map: SectionMap,
        hdr: &MachSection,
        mv: Option<Move>,
        key: OutputSectionKey,
    ) -> Option<(usize, Destination)> {
        if let Some(&section) = self.by_key.get(&key) {
            return section;
        }
        let section = destination(args, map, hdr, mv).map(|dest| {
            let n = self.by_name.len();
            let section = *self.by_name.entry(dest.name).or_insert(n);
            if section == n {
                self.fill_kinds.push(0);
                self.has_tlv_data.push(false);
            }
            // The key holds the section type: note what it brings to
            // the output section once.
            self.fill_kinds[section] |= if hdr.is_zerofill() { 1 } else { 2 };
            if matches!(hdr.section_type(), S_THREAD_LOCAL_REGULAR | S_THREAD_LOCAL_ZEROFILL) {
                self.has_tlv_data[section] = true;
            }
            (section, dest)
        });
        self.by_key.insert(key, section);
        section
    }
}

/// Where an input section goes: the output section's name, the name its
/// flags follow (see output_section_for), and the symbol move that
/// took it there, if one did.
#[derive(Clone, Copy)]
struct Destination {
    name: SectionName,
    flags_name: SectionName,
    moved: Option<MoveOption>,
}

/// Where an input section with header `hdr` goes: to the section the
/// symbol move `m` of its subsection takes it to (see
/// SectionMap::moved_name), if one does, and to its output section
/// (see output_section_for) otherwise; None for one the link consumes.
fn destination(
    args: &crate::cmdline::Args,
    map: SectionMap,
    hdr: &MachSection,
    m: Option<Move>,
) -> Option<Destination> {
    let (seg, sect) = (hdr.segname(), hdr.sectname());
    if let Some(m) = m
        && let Some((moved, flags_name)) = map.moved_name(m, seg, sect, hdr.flags.get())
    {
        return Some(Destination { name: renamed(args, moved), flags_name, moved: Some(m.option) });
    }
    let (name, flags_name) = output_section_for(args, map, seg, sect, hdr.flags.get())?;
    Some(Destination { name, flags_name, moved: None })
}

/// Adds the output section `dest` names, for its first member, an
/// input section with header `hdr` (see first_member_flags).
fn add_output_section_for<E: Target>(
    ctx: &mut Context<E>,
    hdr: &MachSection,
    text: SectionName,
    dest: Destination,
) -> OutputSectionId {
    let flags = first_member_flags(ctx, hdr, text, dest.name, dest.flags_name);
    let id = add_output_section(ctx, dest.name.0, dest.name.1, flags);
    ctx.output_section_mut(id).moved = dest.moved;
    id
}

/// The flags of a new output section, `out`, from those of its first
/// member, an input section with header `hdr` whose flags follow the
/// name `flags_name` (see output_section_for). The first member
/// decides, as in ld-prime: code after data in a section doesn't make
/// it code. An empty member counts if a symbol names a subsection there
/// (see bare_sections), in -r too.
fn first_member_flags<E: Target>(
    ctx: &Context<E>,
    hdr: &MachSection,
    text: SectionName,
    out: SectionName,
    flags_name: SectionName,
) -> u32 {
    let relocatable = ctx.args.relocatable;
    let (seg, sect) = (hdr.segname(), hdr.sectname());
    if !relocatable && out == text {
        // ld-prime makes a final image's __text itself, as code,
        // whatever its members (and under its -rename_section name).
        return S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS;
    }
    if merged_name((seg, sect)) == Some(flags_name) {
        // A literal pool folded into __const is constants there,
        // whatever its type.
        return S_REGULAR;
    }
    let mut input = input_section_flags(seg, sect, hdr.flags.get());
    // A kext with classic relocations treats pointer slots as data.
    if ctx.args.is_kext()
        && !ctx.use_chained_fixups()
        && input & SECTION_TYPE == S_NON_LAZY_SYMBOL_POINTERS
    {
        input &= !SECTION_TYPE;
    }
    output_section_flags(flags_name.0, flags_name.1, input, relocatable)
}

/// Adds an empty output section named `seg`,`sect` with `flags`.
fn add_output_section<E: Target>(
    ctx: &mut Context<E>,
    seg: &'static [u8],
    sect: &'static [u8],
    flags: u32,
) -> OutputSectionId {
    let mut osec = OutputSection::new(seg, sect);
    osec.hdr.flags = flags;
    let id = OutputSectionId::new(ctx.output_sections.len() as u32);
    ctx.output_sections.push(osec);
    ctx.chunks.push(ChunkId::Output(id));
    id
}

/// The output section named `name`, if there is one.
fn find_output_section<E: Target>(ctx: &Context<E>, name: SectionName) -> Option<OutputSectionId> {
    let (seg, sect) = name;
    let i = ctx.output_sections.iter().position(|o| o.hdr.segname == seg && o.hdr.sectname == sect);
    i.map(|i| OutputSectionId::new(i as u32))
}

/// Makes each output section that renames fill with both zero-fill and
/// file-backed input sections - bits 0 and 1 of `fill_kinds`, by output
/// section - file-backed, with a warning: its zero-fill members are
/// zeros in the file, and no member's contents are lost. (ld-prime gives
/// the section the type of its first member in its own order, and a
/// zero-fill one drops the others' contents.)
fn resolve_zerofill_conflicts<E: Target>(ctx: &mut Context<E>, fill_kinds: &[u8]) {
    for (i, _) in fill_kinds.iter().enumerate().filter(|&(_, &kinds)| kinds == 3) {
        let hdr = &mut ctx.output_sections[i].hdr;
        let ty = match hdr.flags & SECTION_TYPE {
            S_ZEROFILL | S_GB_ZEROFILL => S_REGULAR,
            S_THREAD_LOCAL_ZEROFILL => S_THREAD_LOCAL_REGULAR,
            ty => ty,
        };
        hdr.flags = (hdr.flags & !SECTION_TYPE) | ty;
        warn!(
            "section {},{} has both zero-fill and file-backed input sections; it is laid out \
             in the file",
            display(hdr.segname),
            display(hdr.sectname)
        );
    }
}

/// The output section of a record the linker rewrote in place of a
/// subsection of the input section `hdr`, as the input's would go (see
/// destination), under the symbol move `m`. The section is made here
/// if no input subsection went there, or every one was replaced.
pub(crate) fn record_section<E: Target>(
    ctx: &mut Context<E>,
    hdr: &MachSection,
    text: SectionName,
    m: Option<Move>,
) -> Option<OutputSectionId> {
    let dest = destination(&ctx.args, SectionMap::final_link(ctx), hdr, m)?;
    let id = find_output_section(ctx, dest.name);
    Some(id.unwrap_or_else(|| add_output_section_for(ctx, hdr, text, dest)))
}

/// A record category merging rewrites in place of an input subsection,
/// such as a class's ro data, takes that subsection's position among
/// its output section's members, as ld-prime keeps
/// __OBJC_CLASS_RO_$_Foo where the input had it - in the section a
/// symbol move takes it to, if one does (see symbol_moves). Runs while
/// the members are still in input order; the other synthesized records
/// go in the section's tail.
fn place_replacing_blobs<E: Target>(
    ctx: &mut Context<E>,
    text: SectionName,
    moves: &hashbrown::HashMap<u32, Move>,
) {
    let mut anchors: Vec<_> = ctx
        .data_blobs
        .iter()
        .filter_map(|b| {
            let old = b.replaces?;
            (ctx.isecs[old].replacement == b.isec).then_some((old, b.isec))
        })
        .collect();
    anchors.sort_unstable();
    // Last first: a blob inserted (with its high index) then only ever
    // sits after the members the next, lower anchor is searched among.
    for (replaced, blob) in anchors.into_iter().rev() {
        let isec = &ctx.isecs[replaced as usize];
        let hdr = *isec.hdr(&ctx.objs[isec.file as usize]);
        let Some(id) = record_section(ctx, &hdr, text, moves.get(&blob).copied()) else {
            continue;
        };
        let p2align = ctx.isecs[blob as usize].p2align as u32;
        let osec = ctx.output_section_mut(id);
        let at = osec.members.partition_point(|&m| m < replaced);
        osec.members.insert(at, blob);
        osec.has_blobs = true;
        osec.hdr.p2align = osec.hdr.p2align.max(p2align);
        ctx.isecs[blob as usize].set_output_section(ChunkId::Output(id));
    }
}

/// Lays out the input sections of -sectcreate, of a file's contents,
/// and of -add_empty_section, empty, which gives tools a named anchor
/// (its section$start/end addresses), in command-line order. One that
/// names an input section's output section - after -rename_section and
/// -rename_segment - joins it after the input sections, byte-aligned,
/// as a subsection of the internal object: programs read the data back
/// with getsectiondata, which finds the first section of a name. The
/// others make sections of their own, one of each name, their contents
/// in command-line order.
fn place_sectcreate_inputs<E: Target>(ctx: &mut Context<E>) {
    debug_assert!(ctx.sectcreate_sections.is_empty());
    let map = SectionMap::final_link(ctx);
    let mut contents: Vec<Vec<u8>> = Vec::new();
    for i in 0..ctx.args.sectcreate.len() {
        let sc = &ctx.args.sectcreate[i];
        let name = map.renamed(&ctx.args, (static_name(&sc.segname), static_name(&sc.sectname)));
        let data: &'static [u8] = match &sc.path {
            Some(path) => crate::mapped_file::read(path).unwrap_or_else(|e| {
                fatal!("cannot open -sectcreate file {}: {}", path.display(), error::strerror(&e))
            }),
            None => &[],
        };
        let place = match find_output_section(ctx, name) {
            Some(osec) => InputPlace::Isec(add_sectcreate_isec(ctx, osec, i, data)),
            None => {
                let own = (ctx.sectcreate_sections.iter())
                    .position(|s| s.hdr.segname == name.0 && s.hdr.sectname == name.1);
                let section = own.unwrap_or_else(|| {
                    ctx.sectcreate_sections.push(SectCreateSection::new(name.0, name.1, &[]));
                    contents.push(Vec::new());
                    contents.len() - 1
                });
                let offset = contents[section].len() as u64;
                contents[section].extend_from_slice(data);
                InputPlace::Section { section: section as u32, offset }
            }
        };
        ctx.sectcreate_inputs.push(SectCreateInput { size: data.len() as u64, place });
    }
    for (sec, data) in ctx.sectcreate_sections.iter_mut().zip(contents) {
        sec.hdr.size = data.len() as u64;
        sec.contents = Vec::leak(data);
    }
}

/// Adds -sectcreate option `i`'s input section of `data` to output
/// section `osec`, after its members, as a subsection of the internal
/// object. Returns the subsection.
fn add_sectcreate_isec<E: Target>(
    ctx: &mut Context<E>,
    osec: OutputSectionId,
    i: usize,
    data: &'static [u8],
) -> u32 {
    let sc = &ctx.args.sectcreate[i];
    let hdr = MachSection {
        sectname: bytes_to_name(&sc.sectname),
        segname: bytes_to_name(&sc.segname),
        size: U64::new(data.len() as u64),
        ..Default::default()
    };
    let (file, shndx) = add_synthetic_section(ctx, hdr);
    let id = ctx.isecs.len() as u32;
    ctx.isecs.push(InputSection {
        output_section: ChunkId::Output(osec).pack(),
        flags: InputSection::flags_placed(),
        ..InputSection::new(file, shndx, 0, data.len() as u32, data)
    });
    ctx.output_section_mut(osec).members.push(id);
    id
}

/// Settles the output sections' alignments, which their members raised
/// to the largest of theirs: the thread-local template's sections share
/// the strictest one (see also finish_section_alignments).
pub fn set_section_alignments<E: Target>(ctx: &mut Context<E>) {
    // The thread-local template (the initial values, __thread_data,
    // followed by the zero fill, __thread_bss) is one image dyld copies
    // per thread, so ld-prime gives all its sections, by type, the
    // strictest of their alignments.
    let in_template = |osec: &OutputSection| {
        matches!(osec.hdr.flags & SECTION_TYPE, S_THREAD_LOCAL_REGULAR | S_THREAD_LOCAL_ZEROFILL)
    };
    let template = ctx.output_sections.iter().filter(|o| in_template(o));
    if let Some(p2align) = template.map(|osec| osec.hdr.p2align).max() {
        for osec in ctx.output_sections.iter_mut().filter(|o| in_template(o)) {
            osec.hdr.p2align = p2align;
        }
    }
}

/// Orders each output section's members: the subsections -order_file
/// names first, cold code last, and the rest in input order (see
/// assign_input_sections).
pub fn sort_section_members<E: Target>(ctx: &mut Context<E>) {
    // -order_file moves the subsections it names to the front of their
    // output sections, in the file's order; everything else keeps its
    // input order behind them. A stable sort by rank does both.
    if let Some(ranks) = order_file_ranks(ctx) {
        for osec in &mut ctx.output_sections {
            osec.members.par_sort_by_key(|&id| ranks[id as usize]);
        }
    }

    // Cold code last: clang marks the rarely-run part it splits off a
    // function (foo.cold.1, and the function it came from) N_COLD_FUNC,
    // and ld64 lays those subsections out after every other subsection
    // of their section - in final images and -r outputs alike - so hot
    // code stays dense.
    let mut cold = vec![false; ctx.isecs.len()];
    let mut any = false;
    for obj in &ctx.objs {
        if !obj.is_reachable {
            continue;
        }
        for (msym, &sym_id) in obj.mach_syms.iter().zip(&obj.symbols) {
            if msym.is_stab() || msym.ty() != N_SECT || msym.desc.get() & N_COLD_FUNC == 0 {
                continue;
            }
            if let Some(isec) = ctx.symbols[sym_id].input_section() {
                cold[isec as usize] = true;
                any = true;
            }
        }
    }
    if any {
        for osec in &mut ctx.output_sections {
            osec.members.par_sort_by_key(|&id| cold[id as usize]);
        }
    }
}

/// Ranks every subsection by the -order_file lists: the subsection the
/// first line names gets rank 0 and so on; unlisted subsections rank
/// last. A line names the live subsections of the symbols of its name
/// (of its object, if it names one), and a subsection takes the rank of
/// the first line that names it. A symbol of the object LTO compiled
/// counts as the bitcode file's it came from, if that is known (see
/// lto::origins), unless -no_use_lto_filenames_in_order_file_matching
/// says to take the object's own name, lto.o. -order_file_statistics
/// reports the lines that name nothing.
fn order_file_ranks<E: Target>(ctx: &Context<E>) -> Option<Vec<u64>> {
    use std::sync::atomic::{AtomicBool, Ordering};

    if ctx.args.order_files.is_empty() {
        return None;
    }
    let _t = ctx.timer("order_file_ranks");
    let entries = read_order_files(ctx);
    // A name's lines, as (object, rank).
    type Lines<'a> = Vec<(Option<&'a [u8]>, u64)>;
    let mut rank_of: hashbrown::HashMap<&[u8], Lines> = hashbrown::HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        rank_of.entry(&entry.name).or_default().push((entry.file.as_deref(), i as u64));
    }

    let origins = if ctx.args.lto_filenames_in_order_file {
        crate::lto::origins(ctx)
    } else {
        hashbrown::HashMap::new()
    };

    // Several symbols can name the same subsection, and one line
    // can match local symbols in several objects. The earliest line
    // wins, but every matching line counts for -order_file_statistics.
    let ranks: Vec<_> =
        (0..ctx.isecs.len()).into_par_iter().map(|_| AtomicU64::new(u64::MAX)).collect();
    let found = ctx
        .args
        .order_file_statistics
        .then(|| (0..entries.len()).map(|_| AtomicBool::new(false)).collect::<Vec<_>>());
    ctx.symbols.syms.par_iter().for_each(|sym| {
        let (Some(FileId::Obj(obj)), Some(isec)) = (sym.file(), sym.input_section()) else {
            return;
        };
        let Some(lines) = rank_of.get(sym.name()) else {
            return;
        };
        let isec = ctx.isecs.resolve(isec as usize);
        if !ctx.isecs[isec].is_alive() {
            return;
        }
        let mut obj = obj as usize;
        if ctx.objs[obj].origin == ObjectOrigin::LtoOutput
            && let Some(&Some(origin)) = origins.get(sym.name())
        {
            obj = origin;
        }
        let leaf = ctx.objs[obj].mf.name.file_name().map_or(&[][..], |f| f.as_encoded_bytes());
        for &(_, rank) in lines.iter().filter(|(file, _)| file.is_none_or(|f| leaf == f)) {
            ranks[isec].fetch_min(rank, Ordering::Relaxed);
            if let Some(found) = &found {
                found[rank as usize].store(true, Ordering::Relaxed);
            }
        }
    });
    if let Some(found) = found {
        let found: Vec<_> = found.into_iter().map(AtomicBool::into_inner).collect();
        report_order_file_statistics(&entries, &found);
    }
    Some(ranks.into_iter().map(AtomicU64::into_inner).collect())
}

/// A line of the -order_file lists: [arch:][object-file:]symbol. An
/// arch qualifier gates the whole line; an object qualifier narrows the
/// match to symbols from that file, by leaf name alone as ld-prime
/// compares it: m.o, or lib.a(m.o) for an archive member, but no longer
/// path. Both are bytes, as names are.
struct OrderEntry {
    name: Vec<u8>,
    file: Option<Vec<u8>>,
}

/// Reads the -order_file lists, #-comments and the lines for other
/// architectures left out.
fn read_order_files<E: Target>(ctx: &Context<E>) -> Vec<OrderEntry> {
    use mold_common::bytes::{split_once, trim_space};
    const ARCHS: [&[u8]; 6] = [b"arm64", b"arm64e", b"x86_64", b"i386", b"armv7", b"ppc"];
    let mut entries = Vec::new();
    for path in &ctx.args.order_files {
        // ld64 links on without the order a missing file would give.
        let text = match crate::mapped_file::read(path) {
            Ok(text) => text,
            Err(e) => {
                warn!("cannot open order file {}: {}", path.display(), error::strerror(&e));
                continue;
            }
        };
        for line in mold_common::bytes::lines(text) {
            let mut line = trim_space(line.split(|&c| c == b'#').next().unwrap_or_default());
            if line.is_empty() {
                continue;
            }
            if let Some((first, rest)) = split_once(line, b':')
                && ARCHS.contains(&trim_space(first))
            {
                if trim_space(first) != E::NAME.as_bytes() {
                    continue;
                }
                line = trim_space(rest);
            }
            let (file, name) = match split_once(line, b':') {
                Some((file, name)) => (Some(trim_space(file).to_vec()), trim_space(name)),
                None => (None, line),
            };
            entries.push(OrderEntry { name: name.to_vec(), file });
        }
    }
    entries
}

/// -order_file_statistics: warns about each line that names no symbol
/// (see order_file_ranks), and tells how many did.
fn report_order_file_statistics(entries: &[OrderEntry], found: &[bool]) {
    let mut missing = 0;
    for (entry, _) in entries.iter().zip(found).filter(|&(_, &found)| !found) {
        warn!("can't find function/data for order_file entry: {}", display(&entry.name));
        missing += 1;
    }
    if missing > 0 {
        warn!(
            "only {} out of {} order_file symbols were applicable",
            entries.len() - missing,
            entries.len()
        );
    }
}

/// Computes each input section's offset within its output section, and
/// the output sections' sizes. Code gets range-extension thunks later,
/// once the order of the sections is known (see thunks.rs).
pub fn compute_section_sizes<E: Target>(ctx: &mut Context<E>) {
    ctx.output_sections.par_iter_mut().for_each(|osec| {
        osec.hdr.size = chunks::output_section::layout(&ctx.isecs, &osec.members);
    });
}

/// Creates the sections the linker synthesizes, now that the input
/// sections are laid out in theirs: the stubs and the GOT, the
/// initializer offsets, the Objective-C ones (some of which go in the
/// tail of an input section's output section), those of -sectcreate,
/// the unwind tables and the __LINKEDIT tables, in that order. `moves`
/// are the symbol moves (see symbol_moves::find_moves). sold's
/// create_synthetic_chunks.
pub fn create_synthetic_sections<E: Target>(
    ctx: &mut Context<E>,
    moves: &hashbrown::HashMap<u32, Move>,
) {
    let text = text_section_name(ctx);

    // The stubs, the lazy-binding helper and pointers, the lazy-load
    // helpers and slots, and the GOT, the ones in use, each sized by its
    // update_shdr.
    if !ctx.stubs.symbols.is_empty() {
        chunks::stubs::update_shdr(ctx);
        ctx.chunks.push(ChunkId::Stubs);
    }
    // (A stub bound by weak lookup goes through the GOT; only lazily
    // bound stubs need the helper and lazy pointers.)
    if !ctx.stubs.lazy.is_empty() {
        chunks::stub_helper::update_shdr(ctx);
        ctx.chunks.push(ChunkId::StubHelper);
        chunks::lazy_ptrs::update_shdr(ctx);
        ctx.chunks.push(ChunkId::LazyPtrs);
    }

    // The delay-init stubs and helpers.
    if !ctx.delay_init.stubs.is_empty() {
        chunks::delay_init::update_stubs_shdr(ctx);
        ctx.chunks.push(ChunkId::DelayStubs);
    }
    if !ctx.delay_init.dlopens.is_empty() {
        chunks::delay_init::update_helper_shdr(ctx);
        ctx.chunks.push(ChunkId::DelayHelper);
    }

    // The lazy-load helpers, and their slots.
    if !ctx.lazy_helpers.helpers.is_empty() {
        chunks::lazy_helpers::update_shdr(ctx);
        ctx.chunks.push(ChunkId::LazyHelpers);
    }
    if !ctx.lazy_load_got.slots.is_empty() {
        chunks::lazy_load_got::update_shdr(ctx);
        ctx.chunks.push(ChunkId::LazyLoadGot);
    }

    chunks::got::update_shdr(ctx);
    if !ctx.auth_got.got_syms.is_empty() {
        ctx.chunks.push(ChunkId::AuthGot);
    }
    if !ctx.got.got_syms.is_empty() {
        ctx.chunks.push(ChunkId::Got);
    }

    if !ctx.init_offsets.init_funcs.is_empty() {
        chunks::init_offsets::update_shdr(ctx);
        ctx.chunks.push(ChunkId::InitOffsets);
    }
    add_objc_stubs(ctx);
    place_tail_blobs(ctx);
    chunks::objc_methlist::lay_out_objc_method_lists(ctx, text, moves);

    // The sections the -sectcreate and -add_empty_section options make
    // (see place_sectcreate_inputs).
    for i in 0..ctx.sectcreate_sections.len() {
        ctx.chunks.push(ChunkId::SectCreate(i as u32));
    }

    chunks::objc_imageinfo::create(ctx);
    if ctx.args.fixup_chains_section {
        ctx.chain_starts.hdr.reserved1 = ctx.args.chain_starts_kind;
        ctx.chunks.push(ChunkId::ChainStarts);
    }
    if ctx.args.unwind_info() && chunks::unwind_info::is_needed(ctx) {
        ctx.chunks.push(ChunkId::UnwindInfo);
    }
    chunks::eh_frame::construct(ctx);

    // The __LINKEDIT tables, in ld-prime's order.
    //
    // What dyld reads. A -static image or a kext has no dyld: a -static
    // one has only the fixups -fixup_chains or -no_fixup_chains asks
    // for (chains, or rebase and weak-bind opcodes, never an export
    // trie), or under -pie local relocations to slide by; a kext has
    // its relocations, or on arm64e kernel chains. Legacy LINKEDIT has
    // dyld slide an image that slides by its local relocations; ld-prime
    // writes an export trie after them, which no load command names.
    if ctx.args.legacy_linkedit {
        if !chunks::rebase_info::is_never_slid(ctx) {
            ctx.chunks.push(ChunkId::LocalRelocs);
        }
        ctx.chunks.push(ChunkId::ExportTrie);
    } else if !ctx.args.without_dyld() {
        ctx.chunks.push(ChunkId::ChainedFixups);
        ctx.chunks.push(ChunkId::RebaseInfo);
        ctx.chunks.push(ChunkId::BindInfo);
        ctx.chunks.push(ChunkId::WeakBindInfo);
        ctx.chunks.push(ChunkId::LazyBindInfo);
        ctx.chunks.push(ChunkId::ExportTrie);
    } else if ctx.use_chained_fixups() {
        if !ctx.args.fixup_chains_section {
            ctx.chunks.push(ChunkId::ChainedFixups);
        }
    } else if ctx.args.no_fixup_chains {
        ctx.chunks.push(ChunkId::RebaseInfo);
        ctx.chunks.push(ChunkId::WeakBindInfo);
    } else if ctx.args.pie || ctx.args.is_kext() {
        ctx.chunks.push(ChunkId::LocalRelocs);
    }
    // An empty one marks an image -no_shared_cache_eligible keeps out
    // of the shared cache.
    if ctx.args.shared_region || (ctx.args.shared_cache_marker && !ctx.args.preload) {
        ctx.chunks.push(ChunkId::SplitInfo);
    }
    if !ctx.lazy_load_info.dylibs.is_empty() {
        ctx.chunks.push(ChunkId::LazyLoadInfo);
    }
    ctx.chunks.push(ChunkId::FunctionStarts);
    if ctx.args.data_in_code_info {
        ctx.chunks.push(ChunkId::DataInCode);
    }
    if ctx.args.make_mergeable {
        ctx.chunks.push(ChunkId::MergeableRecord);
    }
    ctx.chunks.push(ChunkId::Symtab);
    if (ctx.args.is_kext() && !ctx.use_chained_fixups()) || ctx.args.legacy_linkedit {
        ctx.chunks.push(ChunkId::ExternRelocs);
    }
    // (Sized once the sections are in order, see assign_indices.)
    if chunks::indirect_symtab::sections(ctx).next().is_some() {
        ctx.chunks.push(ChunkId::IndirectSymtab);
    }
    ctx.chunks.push(ChunkId::Strtab);
    if ctx.args.adhoc_codesign {
        ctx.chunks.push(ChunkId::CodeSignature);
    }
}

/// Adds the objc_msgSend$ stubs to the output, and appends their
/// selector strings and reference slots to the sections of those names
/// (as their tail): the Objective-C runtime uniques the selectors of
/// one __objc_selrefs section per image, and a second one would leave
/// every compiler-emitted @selector() unregistered. The input
/// subsections are placed already, so the tail's offset and the
/// section's final size are known here.
fn add_objc_stubs<E: Target>(ctx: &mut Context<E>) {
    if !ctx.objc_stubs.symbols.is_empty() {
        chunks::objc_stubs::update_shdr(ctx);
        ctx.chunks.push(ChunkId::ObjcStubs);
    }

    let methname_size = ctx.objc_stubs.methname_data.len() as u64;
    let selrefs_size =
        (ctx.objc_stubs.symbols.len() + ctx.objc_stubs.extra_selrefs.len()) as u64 * 8;
    let map = SectionMap::final_link(ctx);
    if methname_size > 0 {
        let (name, _) =
            output_section_for(&ctx.args, map, b"__TEXT", b"__objc_methname", S_CSTRING_LITERALS)
                .unwrap();
        let tail = Tail::ObjcMethname;
        let id = tail_section(ctx, name, S_CSTRING_LITERALS, 0, tail, methname_size);
        ctx.objc_stubs.methname = Some(id);
    }
    if selrefs_size > 0 {
        let (name, _) =
            output_section_for(&ctx.args, map, b"__DATA", b"__objc_selrefs", S_LITERAL_POINTERS)
                .unwrap();
        let tail = Tail::ObjcSelrefs;
        let id = tail_section(ctx, name, S_REGULAR, 3, tail, selrefs_size);
        ctx.objc_stubs.selrefs = Some(id);
    }
}

/// The synthesized Objective-C records not placed among the inputs go
/// in the tail of the section they name.
fn place_tail_blobs<E: Target>(ctx: &mut Context<E>) {
    let unplaced =
        |ctx: &Context<E>, b: &DataBlob| ctx.isecs[b.isec as usize].output_section().is_none();
    let mut sects: Vec<&'static [u8]> =
        ctx.data_blobs.iter().filter(|b| unplaced(ctx, b)).map(|b| b.sect).collect();
    sects.sort();
    sects.dedup();
    for sect in sects {
        let map = SectionMap::final_link(ctx);
        let ((seg, out), _) = output_section_for(&ctx.args, map, b"__DATA", sect, 0).unwrap();
        // Each record at its own alignment (a pointer's, but for the
        // lazy-load flag words), the tail at the first one's; laid out
        // from where the tail will start, so that the offsets within
        // the section are aligned.
        let blobs: Vec<(u32, u64, u32)> = (ctx.data_blobs.iter())
            .filter(|b| b.sect == sect && unplaced(ctx, b))
            .map(|b| (b.isec, b.size(), ctx.isecs[b.isec as usize].p2align as u32))
            .collect();
        let first = blobs[0].2;
        let start = find_output_section(ctx, (seg, out))
            .map_or(0, |id| align_to(ctx.output_section(id).hdr.size, 1 << first));
        let mut end = start;
        let mut offs = Vec::new();
        for &(isec, size, p2align) in &blobs {
            end = align_to(end, 1 << p2align);
            offs.push((isec, end));
            end += size;
        }
        let size = end - start;
        let id = tail_section(ctx, (seg, out), S_REGULAR, first, Tail::DataBlobs, size);
        let osec = ctx.output_section_mut(id);
        osec.hdr.p2align = blobs.iter().map(|b| b.2).fold(osec.hdr.p2align, u32::max);
        for (isec, off) in offs {
            ctx.isecs[isec as usize].set_output_section(ChunkId::Output(id));
            ctx.isecs[isec as usize].set_offset(off as u32);
        }
    }
}

/// The output section named `name` - created with `flags` if no input
/// made one - with a synthesized `tail` of `tail_size` bytes appended
/// after its input subsections, which are placed already.
fn tail_section<E: Target>(
    ctx: &mut Context<E>,
    name: SectionName,
    flags: u32,
    p2align: u32,
    tail: Tail,
    tail_size: u64,
) -> OutputSectionId {
    let id = find_output_section(ctx, name)
        .unwrap_or_else(|| add_output_section(ctx, name.0, name.1, flags));
    append_tail(ctx.output_section_mut(id), p2align, tail, tail_size);
    id
}

/// Applies -rename_section and -rename_segment to the sections the
/// linker synthesizes, as ld-prime does to all of them - the stubs and
/// their helper, the GOT and lazy pointers, __init_offsets,
/// __eh_frame, the Objective-C ones and -sectcreate's - but
/// __unwind_info, which stays in __TEXT; and moves the mach header to
/// its segment. (The output sections of input sections, and those of
/// -sectcreate, got their renamed names when created.) A -sectcreate
/// __DATA,__interpose moves to __DATA_CONST like an input section (see
/// SectionMap::renamed).
pub fn rename_synthetic_sections<E: Target>(ctx: &mut Context<E>) {
    let map = SectionMap::final_link(ctx);
    if ctx.args.rename_sections.is_empty()
        && ctx.args.rename_segments.is_empty()
        && !map.const_interpose
    {
        return;
    }
    ctx.mach_header.hdr.segname = header_segment(ctx);
    for i in 0..ctx.chunks.len() {
        let id = ctx.chunks[i];
        let hdr = ctx.chunk_header(id);
        if !hdr.is_sect
            || matches!(id, ChunkId::Output(_) | ChunkId::UnwindInfo | ChunkId::SectCreate(_))
        {
            continue;
        }
        let (seg, sect) = map.renamed(&ctx.args, (hdr.segname, hdr.sectname));
        let hdr = ctx.chunk_header_mut(id);
        hdr.segname = seg;
        hdr.sectname = sect;
    }
}

/// Resolves each section$start$/section$end$ and segment$start$/
/// segment$end$ symbol to the output section or segment it names, and
/// creates the sections nothing else does. ld-prime renames the name
/// as it does an input section's - __DATA,__const becomes
/// __DATA_CONST,__const, and -rename_section and -rename_segment
/// apply - or as its own section's (see SectionMap::boundary_name),
/// but merges and drops nothing: section$start$__TEXT$__literal8
/// names an empty __literal8 of its own, with the flags of the
/// standard section of its name (see standard_section_flags), if any.
pub fn add_boundary_sections<E: Target>(ctx: &mut Context<E>) {
    let map = SectionMap::final_link(ctx);
    for i in 0..ctx.boundary_syms.len() {
        let (_, _, seg, sect) = ctx.boundary_syms[i];
        let Some(sect) = sect else {
            ctx.boundary_syms[i].2 = renamed_segment(&ctx.args, seg);
            continue;
        };
        let flags = standard_section_flags(seg, sect).unwrap_or(S_REGULAR);
        let name = map.boundary_name(map.zero_fill_name((seg, sect), flags));
        let (seg, sect) = map.renamed(&ctx.args, name);
        ctx.boundary_syms[i].2 = seg;
        ctx.boundary_syms[i].3 = Some(sect);
        if !ctx.chunks.iter().any(|&id| {
            let hdr = ctx.chunk_header(id);
            hdr.is_sect && hdr.segname == seg && hdr.sectname == sect
        }) {
            let mut sec = SectCreateSection::new(seg, sect, &[]);
            sec.hdr.flags = flags;
            let idx = ctx.sectcreate_sections.len() as u32;
            ctx.sectcreate_sections.push(sec);
            ctx.chunks.push(ChunkId::SectCreate(idx));
        }
    }
}

/// Sorts the chunks into file order, as mold's sort_output_sections
/// does: by segment, then by the kind of a section within its segment
/// (see section_rank), and in creation order among equals - the output
/// sections of the inputs in the order their first members come, then
/// the ones the linker makes. Segment ranks honor -segment_order, then
/// the standard order; segments stay together, and __LINKEDIT is
/// always last. Zero-fill sections go last in their segment so that
/// they take no file space in the middle of it, and -section_order
/// orders the sections of each kind.
pub fn sort_output_sections<E: Target>(ctx: &mut Context<E>) {
    let mut order = ctx.chunks.clone();
    let mut first_seen: hashbrown::HashMap<&'static [u8], usize> = hashbrown::HashMap::new();
    for &id in &order {
        let n = first_seen.len();
        first_seen.entry(ctx.chunk_header(id).segname).or_insert(n);
    }
    let segment_order = &ctx.args.segment_order;
    let static_link = ctx.args.static_link;
    order.sort_by_key(|&id| {
        let hdr = ctx.chunk_header(id);
        // Code in __TEXT_EXEC follows __TEXT. A kext's __DATA_CONST
        // comes after __DATA, as ld-prime places it. The segments of
        // signed pointers, __AUTH_CONST then __AUTH, go before __DATA,
        // but in an image no loader slides by its fixups (a -static or
        // -preload one); __DATA_DIRTY (see symbol_moves) follows __DATA
        // in an image dyld loads. Other segments follow in the order
        // they first appear - in a -static or -preload image, which
        // knows no __DATA_CONST, that one too (with -data_const or in
        // the shared region).
        let standard = match hdr.segname {
            b"__TEXT" | b"__TEXT_EXEC" => 0,
            b"__DATA_CONST" if !ctx.args.without_dyld() => 1,
            b"__AUTH_CONST" if !static_link => 2,
            b"__AUTH" if !static_link => 3,
            b"__DATA" => 4,
            b"__DATA_CONST" if !static_link => 5,
            b"__DATA_DIRTY" if !ctx.args.without_dyld() => 5,
            _ => 6,
        };
        // -segment_order orders the rest: __TEXT, which holds the
        // mach header, stays first and __LINKEDIT last. A -preload
        // image's header precedes its segments but lies in none, and
        // its __TEXT goes where the list says.
        let seg_rank = match (id, hdr.segname) {
            (ChunkId::MachHeader, _) if ctx.args.preload => 0,
            (_, b"__TEXT") if !ctx.args.preload => 0,
            (_, b"__LINKEDIT") => usize::MAX,
            (_, name) => match segment_order.iter().position(|s| s == name) {
                Some(i) => 1 + i,
                None => 1 + segment_order.len() + standard,
            },
        };
        let seg_rank = (seg_rank, first_seen[hdr.segname]);
        (seg_rank, hdr.is_zerofill(), listed_section_rank(ctx, hdr), section_rank(ctx, id))
    });
    ctx.chunks = order;
}

/// Where a chunk goes among those of its segment: the mach header
/// first, then code, then data. The thread-local template is one block
/// dyld copies for each thread, so its initial values come last among
/// the file-backed sections and its zero fill first among the zero-fill
/// ones (see sort_output_sections). An -encryptable image's __oslogstring, which
/// stays unencrypted, follows the rest of __TEXT, the encrypted range
/// (see create_encryption_info_cmd); the code signature ends the file.
fn section_rank<E: Target>(ctx: &Context<E>, id: ChunkId) -> u32 {
    let hdr = ctx.chunk_header(id);
    match id {
        ChunkId::MachHeader => return 0,
        ChunkId::CodeSignature => return u32::MAX,
        _ => {}
    }
    if ctx.args.encryptable && hdr.segname == b"__TEXT" && hdr.sectname == b"__oslogstring" {
        return 5;
    }
    match hdr.flags & SECTION_TYPE {
        S_THREAD_LOCAL_ZEROFILL => 1,
        _ if hdr.flags & S_ATTR_PURE_INSTRUCTIONS != 0 => 2,
        S_THREAD_LOCAL_REGULAR => 4,
        _ => 3,
    }
}

/// Where -section_order puts a section in its segment: the listed
/// sections lead in the list's order, after the mach header and after
/// __text unless the list places it; the rest follow as usual.
fn listed_section_rank<E: Target>(ctx: &Context<E>, hdr: &ChunkHeader) -> usize {
    let Some((_, list)) = ctx.args.section_order.iter().find(|(seg, _)| seg == hdr.segname) else {
        return 0;
    };
    match list.iter().position(|s| *s == hdr.sectname) {
        Some(i) => 1 + i,
        None if !hdr.is_sect || is_text_section(hdr) => 0,
        None => usize::MAX,
    }
}

fn is_text_section(hdr: &ChunkHeader) -> bool {
    hdr.segname == b"__TEXT" && hdr.sectname == b"__text"
}

/// Groups the chunks, in file order, into segments, and numbers the
/// sections: a MachSym's sect is the 1-based ordinal of its section in
/// the load commands.
pub fn create_segments<E: Target>(ctx: &mut Context<E>) {
    let mut segments = Vec::new();
    if ctx.args.pagezero_size > 0 {
        segments.push(OutputSegment::new(b"__PAGEZERO"));
    }
    let mut sect_idx = 1u8;
    for i in 0..ctx.chunks.len() {
        let id = ctx.chunks[i];
        if id == ChunkId::MachHeader && ctx.args.preload {
            continue;
        }
        let segname = ctx.chunk_header(id).segname;
        if segments.last().map(|s: &OutputSegment| s.name) != Some(segname) {
            segments.push(OutputSegment::new(segname));
        }
        segments.last_mut().unwrap().chunks.push(id);
        let hdr = ctx.chunk_header_mut(id);
        if hdr.is_sect {
            hdr.sect_idx = sect_idx;
            sect_idx = sect_idx.wrapping_add(1);
        }
    }
    ctx.segments = segments;
}

/// Gives a segment$start$ or segment$end$ symbol naming a segment the
/// image lacks - no input has one, or -rename_section emptied it - an
/// empty segment (no sections, vmsize 0) to point at, as ld-prime
/// does: just before __LINKEDIT and at its address, in the order of
/// the symbols' names.
pub fn add_boundary_segments<E: Target>(ctx: &mut Context<E>) {
    let mut syms: Vec<(&[u8], &'static [u8])> = ctx
        .boundary_syms
        .iter()
        .filter(|(_, _, seg, sect)| sect.is_none() && !ctx.segments.iter().any(|s| s.name == *seg))
        .map(|&(id, _, seg, _)| (ctx.symbols[id].name(), seg))
        .collect();
    syms.sort_unstable();
    let mut missing: Vec<&'static [u8]> = Vec::new();
    for (_, seg) in syms {
        if !missing.contains(&seg) {
            missing.push(seg);
        }
    }
    let linkedit = ctx.segments.len() - 1;
    ctx.segments.splice(linkedit..linkedit, missing.into_iter().map(OutputSegment::new));
}

/// The -stack_size stack of an executable that starts from
/// LC_UNIXTHREAD: a segment of address space alone before __LINKEDIT,
/// pinned where resolve_stack says.
pub fn add_stack_segment<E: Target>(ctx: &mut Context<E>) {
    if ctx.args.unixthread && ctx.args.stack_size != 0 {
        let linkedit = ctx.segments.len() - 1;
        ctx.segments.insert(linkedit, OutputSegment::new(b"__UNIXSTACK"));
    }
}

/// Settles each section's alignment in output order, the linker's own
/// (__stubs, __got, __unwind_info...) as well, and warns about a section
/// in that order as ld-prime does. -sectalign sets the alignment, e.g.
/// to page-align a blob that will be mapped or measured separately;
/// ld64 lowers it too, with a warning: its members keep their offsets
/// within the section, so one may end up misaligned (a fixup that can't
/// reach it then fails). Then a section cannot be aligned beyond its
/// segment's (the page, unless -segalign says otherwise): ld64 reduces
/// the alignment with a warning (an x86-64 .align 16 asks for 64KB),
/// which -no_warn_reduced_section_align silences (not -sectalign's) -
/// but not in a -static or -preload image or a kext, which no dyld
/// maps: ld-prime starts the section's segment on the alignment there
/// (see segment_start_align).
pub fn finish_section_alignments<E: Target>(ctx: &mut Context<E>) {
    let capped = !ctx.args.relocatable && !ctx.args.static_link && !ctx.args.is_kext();
    let max = ctx.args.segment_align.max(1).trailing_zeros();
    let warn_capped = ctx.args.warn_reduced_section_align;
    for id in ctx.chunks.clone() {
        let hdr = ctx.chunk_header(id);
        if !hdr.is_sect {
            continue;
        }
        let sectalign = ctx
            .args
            .sectalign
            .iter()
            .find(|(seg, sect, _)| hdr.segname == seg && hdr.sectname == *sect);
        let sectalign = sectalign.map(|&(_, _, p2align)| p2align as u32);
        let hdr = ctx.chunk_header_mut(id);
        if let Some(p2align) = sectalign {
            if p2align < hdr.p2align {
                warn!(
                    "-sectalign reduces alignment of {},{} from {} to {}",
                    display(hdr.segname),
                    display(hdr.sectname),
                    1u64 << hdr.p2align,
                    1u64 << p2align
                );
            }
            hdr.p2align = p2align;
        }
        if capped && hdr.p2align > max {
            if warn_capped {
                warn!(
                    "reducing alignment of section {},{} from 0x{:x} to 0x{:x} because it exceeds segment maximum alignment",
                    display(hdr.segname),
                    display(hdr.sectname),
                    1u64 << hdr.p2align,
                    1u64 << max
                );
            }
            hdr.p2align = max;
        }
    }

    // dyld wants its code at a stable address, whatever its load
    // commands take: ld64 aligns its __text to 4 KiB, on any target and
    // whatever the inputs or -sectalign ask, and leaves no room between
    // the load commands and it (see chunks::header_pad).
    if ctx.args.is_dylinker()
        && let Some(id) = find_output_section(ctx, text_section_name(ctx))
    {
        ctx.output_sections[id.index()].hdr.p2align = 12;
    }
}

/// ld-prime's warnings for a -segment_order that places __TEXT or
/// __LINKEDIT where they cannot go, or leaves segments out (they follow
/// the listed ones in the usual order). The __TEXT of a -preload image
/// holds no mach header, and is ordered like any other segment.
pub fn check_segment_order<E: Target>(ctx: &Context<E>) {
    let order = &ctx.args.segment_order;
    if order.is_empty() {
        return;
    }
    let (text_pos, text_place) =
        if ctx.args.pagezero_size > 0 { (1, "second") } else { (0, "first") };
    let has_text = !ctx.args.preload && ctx.segments.iter().any(|s| s.name == b"__TEXT");
    if has_text && order.iter().position(|s| s == b"__TEXT").is_some_and(|i| i != text_pos) {
        warn!("-segment_order of __TEXT is ignored, the segment must be ordered {text_place}");
    }
    if order.iter().position(|s| s == b"__LINKEDIT").is_some_and(|i| i != order.len() - 1) {
        warn!("-segment_order of __LINKEDIT is ignored, the segment must be ordered last");
    }
    for seg in &ctx.segments {
        let fixed = match seg.name {
            b"__PAGEZERO" | b"__LINKEDIT" => true,
            b"__TEXT" => !ctx.args.preload,
            _ => false,
        };
        if !fixed && !order.iter().any(|s| s == seg.name) {
            warn!("-segment_order should list all segments, {} is missing", display(seg.name));
        }
    }
}

/// ld-prime refuses a -section_order that puts a zero-fill section, which
/// has no file bytes, ahead of one with contents: the listed sections
/// lead their segment, so a listed zero-fill section must follow every
/// other section with contents, listed or not.
pub fn check_section_order<E: Target>(ctx: &Context<E>) {
    for (seg, list) in &ctx.args.section_order {
        let sects: Vec<&ChunkHeader> = ctx
            .chunks
            .iter()
            .map(|&id| ctx.chunk_header(id))
            .filter(|hdr| hdr.is_sect && hdr.segname == seg)
            .collect();
        // ld-prime's order: the listed sections, then the others but an
        // unlisted __text, which leads them all.
        let listed = list.iter().filter_map(|name| sects.iter().find(|hdr| hdr.sectname == *name));
        let others = sects
            .iter()
            .filter(|hdr| !list.iter().any(|s| s == hdr.sectname) && !is_text_section(hdr));
        let order: Vec<&&ChunkHeader> = listed.chain(others).collect();
        if let Some(i) = order.iter().position(|hdr| hdr.is_zerofill())
            && order[i..].iter().any(|hdr| !hdr.is_zerofill())
        {
            fatal!(
                "{} is zero-fill, it should be ordered at the end of the segment {}, or alongside other zero-fill sections",
                display(order[i].sectname),
                display(seg)
            );
        }
    }
}

/// An image bound for the shared region (see resolve_shared_region)
/// may not carry interposing tuples, which the dyld shared cache
/// builder refuses. ld-prime finds them as dyld does - a section named
/// __interpose in a segment whose name starts with __DATA or __AUTH,
/// by its final name - and rejects even an empty one, naming the last
/// in the image.
pub fn check_interposing<E: Target>(ctx: &Context<E>) {
    if !ctx.args.shared_region {
        return;
    }
    let is_interpose = |hdr: &&ChunkHeader| {
        hdr.is_sect
            && hdr.sectname == b"__interpose"
            && (hdr.segname.starts_with(b"__DATA") || hdr.segname.starts_with(b"__AUTH"))
    };
    if let Some(hdr) = ctx.chunks.iter().map(|&id| ctx.chunk_header(id)).rfind(is_interpose) {
        error!(
            "Shared cache eligible dylib cannot use interposing tuples (found in '{} {}').  \
             Remove interposing tuples, or opt out of the shared cache using the build setting \
             'LD_SHARED_CACHE_ELIGIBLE=NO' (or linker flag '-not_for_dyld_shared_cache')",
            display(hdr.segname),
            display(hdr.sectname)
        );
    }
}

/// Fails the link if the mach header's segment does not come first
/// after __PAGEZERO. A -static image's header moves with
/// -rename_segment __TEXT, and only -segment_order can then put its
/// segment there.
pub fn check_header_segment<E: Target>(ctx: &Context<E>) {
    if ctx.chunks.first() != Some(&ChunkId::MachHeader) {
        fatal!("Invalid -segment_order, __TEXT must be the first segment after zero page");
    }
}

/// -no_zero_fill_sections gives every zero-fill section its bytes in
/// the file, for a loader that copies segments from the file without
/// zero-filling them (the x86-64 XNU kernel's booter): ld-prime makes
/// such a section regular, once it has taken its place at the end of
/// its segment. A thread-local one becomes S_THREAD_LOCAL_REGULAR, not
/// S_REGULAR as in ld-prime (which ld64 left thread-local): dyld finds
/// the thread-local template by those two types.
pub fn fill_zero_fill_sections<E: Target>(ctx: &mut Context<E>) {
    for osec in &mut ctx.output_sections {
        let hdr = &mut osec.hdr;
        let regular = match hdr.flags & SECTION_TYPE {
            S_ZEROFILL => S_REGULAR,
            S_THREAD_LOCAL_ZEROFILL => S_THREAD_LOCAL_REGULAR,
            _ => continue,
        };
        hdr.flags = (hdr.flags & !SECTION_TYPE) | regular;
    }
}

/// Publishes selected imports without reexporting their whole dylib:
/// those -reexported_symbols_list names, and those an export list
/// matches - an export list re-exports a dylib's symbol it names (a
/// plain name is an initial undefine, so it is always in the link) or a
/// pattern of it matches one the link imports anyway.
pub fn create_symbol_reexports<E: Target>(ctx: &mut Context<E>) {
    let exported = ctx.args.exported_symbols.as_ref();
    if ctx.args.reexported_symbols.is_empty() && exported.is_none() {
        return;
    }
    let targets: Vec<_> = ctx
        .symbols
        .syms
        .iter()
        .enumerate()
        .filter(|(_, sym)| {
            let name = sym.name();
            matches!(sym.file(), Some(FileId::Dylib(_)))
                && (ctx.args.reexported_symbols.find(name) != -1
                    || exported.is_some_and(|exported| exported.find(name) != -1))
        })
        .map(|(i, _)| i as u32)
        .collect();
    // A symbol of a library the image re-exports whole (to which it
    // binds, so not one only that library re-exports in turn from a
    // public location) is exported already.
    let (redundant, targets): (Vec<u32>, Vec<u32>) = targets.into_iter().partition(|&id| {
        matches!(ctx.symbols[id].file(),
            Some(FileId::Dylib(d)) if ctx.dylibs.get(d as usize).is_some_and(|d| d.is_reexported))
    });
    ctx.redundant_reexports = redundant;
    let internal = ctx.internal_obj.unwrap() as u32;
    for target in targets {
        let name = ctx.symbols[target].name();
        // Keep the import as the target of references within this
        // image, and add a separate, same-name N_INDR export. Apple
        // emits both entries too; the export has no local address.
        let alias = ctx.symbols.add_local(name);
        let sym = &mut ctx.symbols[alias];
        sym.set_file(FileId::Obj(internal));
        sym.set_extern(true);
        ctx.indirect_aliases.insert(alias, target);
        ctx.args.forced_undefined.push(name.to_vec());
    }
}

/// ld-prime adds nothing to the exports for a symbol an export list
/// would re-export that a library the image re-exports whole exports
/// already, but warns of each, naming that library's file. The
/// warnings come by symbol name.
pub fn warn_redundant_reexports<E: Target>(ctx: &Context<E>) {
    let mut found: Vec<(&[u8], &Path)> = (ctx.redundant_reexports.iter())
        .filter_map(|&id| {
            let Some(FileId::Dylib(d)) = ctx.symbols[id].file() else { return None };
            Some((ctx.symbols[id].name(), ctx.dylibs[d as usize].path.as_path()))
        })
        .collect();
    found.sort();
    for (name, file) in found {
        let name = display(name);
        warn!(
            "explicit re-export for symbol '{name}' is redundant because it is already re-exported from dylib '{}'",
            file.display()
        );
    }
}

/// Defines the symbols of the mach header and the layout boundaries.
pub fn add_synthetic_symbols<E: Target>(ctx: &mut Context<E>) {
    let internal = ctx.internal_obj.expect("internal object not created yet") as u32;
    let header_addr = mach_header_addr(ctx);
    // An executable exports its mach header as __mh_execute_header,
    // unless it is a -preload image, whose header is in no segment. A
    // dylib, a bundle or dyld may find its own by a name for its kind,
    // which ld-prime defines as it does ___dso_handle, out of the symbol
    // table.
    let header_name = match ctx.args.output_type {
        MH_EXECUTE if !ctx.args.preload => Some((&b"__mh_execute_header"[..], true)),
        MH_DYLIB => Some((&b"__mh_dylib_header"[..], false)),
        MH_BUNDLE => Some((&b"__mh_bundle_header"[..], false)),
        MH_DYLINKER => Some((&b"__mh_dylinker_header"[..], false)),
        _ => None,
    };
    if let Some((name, is_extern)) = header_name {
        define_header_symbol(ctx, name, internal, header_addr, is_extern);
    }
    // ___dso_handle identifies the image; C++ static destructors pass it
    // to __cxa_atexit. It resolves to the mach header but is never
    // exported.
    define_header_symbol(ctx, b"___dso_handle", internal, header_addr, false);

    claim_boundary_symbols(ctx, internal);
}

/// Defines `name` at the mach header unless an input does, as a symbol
/// of the internal object: an external one, or a local one, which the
/// symbol table leaves out.
fn define_header_symbol<E: Target>(
    ctx: &mut Context<E>,
    name: &'static [u8],
    internal: u32,
    addr: u64,
    is_extern: bool,
) {
    let id = ctx.symbols.intern(name);
    let sym = &mut ctx.symbols[id];
    if !sym.is_defined() {
        sym.set_file(FileId::Obj(internal));
        sym.value = addr;
        sym.layout_sect = 1;
        sym.set_extern(is_extern);
    }
}

/// N_INDR and -alias give a definition another name at the same
/// address. Wait for convert_common_symbols to allocate the storage
/// for tentative definitions before copying their locations.
pub fn add_aliases<E: Target>(ctx: &mut Context<E>) -> Vec<SymbolId> {
    let mut aliases = Vec::new();
    let mut bases = hashbrown::HashMap::new();
    for (i, obj) in ctx.objs.iter().enumerate().filter(|(_, obj)| obj.is_reachable) {
        for &(alias, target) in &obj.aliases {
            if ctx.symbols[alias].file() == Some(FileId::Obj(i as u32)) {
                aliases.push(alias);
                bases.insert(alias, target);
            }
        }
    }
    if !ctx.args.relocatable {
        for (existing, new) in &ctx.args.aliases {
            let dst = ctx.symbols.lookup(new);
            // Avoid interning a name just to drop it in finish_aliases.
            if dst.is_none()
                && crate::dead_strip::strips_dead_code(ctx)
                && !crate::dead_strip::keeps_export(ctx, new)
            {
                continue;
            }
            let dst = dst
                .unwrap_or_else(|| ctx.symbols.intern(mold_common::mem::leak_bytes(new.clone())));
            if ctx.symbols[dst].is_defined() {
                continue;
            }
            ctx.symbols[dst].set_command_line_alias(true);
            let src = ctx.symbols.lookup(existing).unwrap();
            if bases.insert(dst, src).is_none() {
                aliases.push(dst);
            }
        }
    }

    let mut path = Vec::new();
    for &dst in &aliases {
        // Aliases may name each other in either order. Shorten each
        // chain as we go so a long chain takes linear time.
        let mut src = dst;
        while let Some(&next) = bases.get(&src) {
            if path.len() == bases.len() {
                let kind =
                    if ctx.symbols[src].is_command_line_alias() { "-alias" } else { "N_INDR" };
                fatal!("cycle in {kind} involving '{}'", display(ctx.symbols[src].name()));
            }
            path.push(src);
            src = next;
        }
        for id in path.drain(..) {
            bases.insert(id, src);
        }

        // Retain an input definition's owner for duplicate checks.
        // Command-line aliases take their base's owner, or the internal
        // object for an import. An undefined -alias base is itself an
        // initial undefined, reported with the other undefined symbols.
        let base = &ctx.symbols[src];
        let (file, isec, value) = (base.file(), base.input_section(), base.value);
        let layout_sect = base.layout_sect;
        let sym = &mut ctx.symbols[dst];
        if let Some(FileId::Obj(owner)) = file {
            if sym.is_command_line_alias() {
                sym.set_file(FileId::Obj(owner));
                sym.set_extern(true);
            }
            sym.set_input_section(isec);
            sym.value = value;
            if layout_sect != 0 {
                sym.layout_sect = layout_sect;
                ctx.layout_aliases.push((dst, src));
            }
        } else {
            // An alias of an import has no address: re-export the name
            // and bind references to the import. A -r link also keeps
            // an unresolved alias for the next link.
            if sym.is_command_line_alias() {
                if file.is_none() {
                    continue;
                }
                sym.set_file(FileId::Obj(ctx.internal_obj.unwrap() as u32));
                sym.set_extern(true);
            }
            ctx.indirect_aliases.insert(dst, src);
        }
        if ctx.args.make_mergeable {
            ctx.mergeable_record.aliases.push((dst, src));
        }
    }
    aliases
}

/// An alias shares its base's address, but the base being live does
/// not keep the alias. Wait for dead stripping to mark live references
/// before dropping unused names. Return whether any references may
/// need redirecting to an import after checking duplicate definitions.
pub fn finish_aliases<E: Target>(ctx: &mut Context<E>, aliases: Vec<SymbolId>) -> bool {
    let mut redirect = false;
    for id in aliases {
        let sym = &ctx.symbols[id];
        if crate::dead_strip::strips_dead_code(ctx)
            && !sym.is_used()
            && !crate::dead_strip::is_symbol_root(ctx, sym)
        {
            ctx.symbols[id].clear_file();
            ctx.symbols[id].set_input_section(None);
            ctx.indirect_aliases.remove(&id);
        } else if let Some(&target) = ctx.indirect_aliases.get(&id) {
            // A relocation may name a definition in the same object,
            // even when there is no N_UNDF for it anywhere in the link.
            redirect = true;
            ctx.symbols[target].mark_used();
        }
    }
    redirect
}

/// An N_INDR publishes a name but has no address. Bind references in
/// this image to the import itself, so they use its stub, GOT entry and
/// dyld bind name. Relocations go through the object's symbol table,
/// while unwind records already hold their personality's symbol id.
pub fn redirect_import_aliases<E: Target>(ctx: &mut Context<E>) {
    let aliases = &ctx.indirect_aliases;
    let redirect = |id: &mut SymbolId| {
        if let Some(&target) = aliases.get(id) {
            *id = target;
        }
    };
    ctx.objs.par_iter_mut().filter(|obj| obj.is_reachable).for_each(|obj| {
        let range =
            if obj.aliases.is_empty() { obj.global_range() } else { 0..obj.mach_syms.len() };
        for id in &mut obj.symbols[range] {
            redirect(id);
        }
    });
    for rec in &mut ctx.unwind_records {
        if rec.personality().is_some() {
            redirect(&mut rec.personality_sym);
        }
    }
    for id in ctx.cies.iter_mut().filter_map(|cie| cie.personality.as_mut()) {
        redirect(id);
    }
}

/// A section$start/end or segment$start/end symbol: (symbol, is_start,
/// segment, section), the names those the symbol gives until the
/// layout renames them.
pub type BoundarySym = (SymbolId, bool, &'static [u8], Option<&'static [u8]>);

/// Claims ld64's layout-boundary symbols: an undefined reference to
/// section$start$__SEG$__sect (or $end$, or segment$start$__SEG /
/// segment$end$__SEG) resolves to the boundary's final address, and
/// wills the named section into existence if nothing else creates it.
/// Their values can only be known after layout, so they are patched in
/// fix_synthetic_symbols.
fn claim_boundary_symbols<E: Target>(ctx: &mut Context<E>, internal: u32) {
    for id in 0..ctx.symbols.syms.len() {
        let sym = &ctx.symbols[id];
        if !sym.is_used() || sym.is_defined() {
            continue;
        }
        let parsed = if let Some(rest) = sym.name().strip_prefix(b"section$") {
            split_once(rest, b'$').and_then(|(which, rest)| {
                split_once(rest, b'$').map(|(seg, sect)| (which == b"start", seg, Some(sect)))
            })
        } else if let Some(rest) = sym.name().strip_prefix(b"segment$") {
            split_once(rest, b'$').map(|(which, seg)| (which == b"start", seg, None))
        } else {
            None
        };
        let Some((is_start, seg, sect)) = parsed else {
            continue;
        };
        let sym = &mut ctx.symbols[id];
        sym.set_file(FileId::Obj(internal));
        sym.set_extern(false);
        sym.layout_sect = 1;
        ctx.boundary_syms.push((id as u32, is_start, seg, sect));
    }
    // Empty sections with equal rank keep their creation order. Create
    // them by boundary name just as add_boundary_segments does.
    ctx.boundary_syms.sort_unstable_by_key(|&(id, ..)| ctx.symbols[id].name());
}

/// Fills in the boundary symbols' addresses and returns whether an
/// exported alias changed value.
fn fix_synthetic_symbols<E: Target>(ctx: &mut Context<E>) -> bool {
    for i in 0..ctx.boundary_syms.len() {
        let (id, is_start, seg, sect) = ctx.boundary_syms[i];
        let (value, idx) = match sect {
            Some(sect) => {
                let Some(hdr) = ctx
                    .chunks
                    .iter()
                    .map(|&id| ctx.chunk_header(id))
                    .find(|hdr| hdr.is_sect && hdr.segname == seg && hdr.sectname == sect)
                else {
                    fatal!("no section for boundary symbol: {}", ctx.symbols[id]);
                };
                (if is_start { hdr.addr } else { hdr.addr + hdr.size }, hdr.sect_idx)
            }
            None => {
                let Some(segment) = ctx.segments.iter().find(|s| s.name == seg) else {
                    fatal!("no segment for boundary symbol: {}", ctx.symbols[id]);
                };
                let addr = segment.cmd.vmaddr.get();
                (if is_start { addr } else { addr + segment.cmd.vmsize.get() }, 1)
            }
        };
        ctx.symbols[id].value = value;
        ctx.symbols[id].layout_sect = idx;
    }

    // A -preload image's mach header is in no segment; ___dso_handle
    // names the start of __TEXT, where the header would be, as in
    // ld-prime.
    if ctx.args.preload
        && let Some(text) = ctx.segments.iter().find(|s| s.name == b"__TEXT")
        && let Some(id) = ctx.symbols.lookup(b"___dso_handle")
        && ctx.symbols[id].input_section().is_none()
    {
        ctx.symbols[id].value = text.cmd.vmaddr.get();
    }

    let mut changed = false;
    for &(alias, target) in &ctx.layout_aliases {
        let value = ctx.symbols[target].value;
        ctx.symbols[alias].layout_sect = ctx.symbols[target].layout_sect;
        let sym = &mut ctx.symbols[alias];
        if sym.value != value {
            sym.value = value;
            changed |= sym.is_defined() && sym.is_extern() && !sym.is_private_extern();
        }
    }
    changed
}

/// The address the segments are laid out from: -image_base (or
/// -segaddr __TEXT) as resolve_image_base settles it, else the end
/// of __PAGEZERO. __TEXT, and the mach header with it, goes here
/// unless -segaddr pins __TEXT in a PIE executable, which then
/// fails to link.
fn image_base<E: Target>(ctx: &Context<E>) -> u64 {
    ctx.args.image_base.unwrap_or(ctx.args.pagezero_size)
}

/// The mach header's address, the start of its segment: where -segaddr
/// pins that segment, or else the image base.
fn mach_header_addr<E: Target>(ctx: &Context<E>) -> u64 {
    ctx.args.segaddr(header_segment(ctx)).unwrap_or(image_base(ctx))
}

/// Lays out the output: each segment's contents in file order, and the
/// segments in the address space. Where ld-prime puts a segment can
/// depend on the size of any other one (place_segments), so a segment
/// is laid out where it would go after the ones before it first and
/// moved once all are sized - all but the mach header's segment
/// (__TEXT), whose address is known up front (mach_header_addr) and
/// whose __unwind_info encodes the final addresses of its functions
/// (and of the others once they are placed: see
/// unwind_info::finish_unwind_info). __LINKEDIT comes last: its tables
/// read every other address.
pub fn set_osec_offsets<E: Target>(ctx: &mut Context<E>) {
    let linkedit = ctx.segments.len() - 1;
    debug_assert_eq!(ctx.segments[linkedit].name, b"__LINKEDIT");

    // Range-extension thunks go in before the first placement, unless
    // only the placement can tell whether a branch may be out of reach;
    // the code is then placed again with them if it turns out so.
    let need_thunks = crate::thunks::need_thunks(ctx);
    if need_thunks == Some(true) {
        crate::thunks::create_range_extension_thunks(ctx);
    }
    let mut fileoff = lay_out_segments_with_unwind_info(ctx);
    if need_thunks.is_none() && crate::thunks::code_span(ctx) > E::BRANCH_RANGE / 2 {
        crate::thunks::create_range_extension_thunks(ctx);
        fileoff = lay_out_segments_with_unwind_info(ctx);
    }

    while !chunks::chain_starts::finish_chain_starts(ctx) {
        fileoff = lay_out_segments(ctx);
    }

    // The thunk entries' addresses are recorded on their symbols now
    // that the sections are placed.
    crate::thunks::gather_thunk_addresses(ctx);

    check_segments(ctx);

    // Thread-local data (of input sections so typed) that a rename put
    // in a section of another type is no part of the template: the
    // offset from the template's start its variables' descriptors hold
    // falls outside it. ld-prime reports data before the template,
    // whose offset wraps past 4GB; mold also data after it, of which
    // ld-prime writes an image dyld refuses, and data with no template
    // left, on which ld-prime crashes.
    if ctx.output_sections.iter().any(|osec| osec.has_tlv_data && !osec.hdr.is_thread_local()) {
        error!("thread-locals too large.  Max 4GB for 64-bit architectures");
    }
    mold_common::error::checkpoint();

    // The fixup builders leave a text relocation's alignment alone.
    ctx.text_reloc_ranges = text_reloc_ranges(ctx);
    // Unlike the boundary symbols themselves, their aliases can
    // appear in the export trie. Give them their addresses first.
    if !ctx.layout_aliases.is_empty() {
        fix_synthetic_symbols(ctx);
    }
    build_linkedit_tables(ctx);
    loop {
        ctx.output_size = layout_segment(ctx, linkedit, fileoff, 0);
        place_linkedit(ctx);
        if !fix_synthetic_symbols(ctx) || ctx.args.without_dyld() {
            break;
        }
        // Only an alias of a __LINKEDIT boundary can change here.
        // Its new address may take a different number of ULEB bytes.
        let trie = chunks::export_trie::encode_export_trie(ctx, &sorted_globals(ctx));
        ctx.export_trie.hdr.size = trie.len() as u64;
        ctx.export_trie.contents = trie;
    }

    ctx.tls_begin = crate::tls::tls_begin(ctx);
}

/// The address ranges of the segments mapped without write permission,
/// where a pointer that needs a fixup (a rebase or a bind) is a text
/// relocation: the loader would have to make the segment writable to
/// apply it. None if the output may have text relocations
/// (Args::text_relocs) or has no fixups at all: an image nothing
/// slides has no rebases, and only a -static one has no binds either.
fn text_reloc_ranges<E: Target>(ctx: &Context<E>) -> Vec<Range<u64>> {
    if ctx.args.text_relocs || (ctx.args.static_link && !ctx.args.pie) {
        return Vec::new();
    }
    ctx.segments
        .iter()
        .filter(|seg| {
            seg.name != b"__PAGEZERO"
                && seg.name != b"__LINKEDIT"
                && chunks::segment_prots(ctx, seg).1 & VM_PROT_WRITE == 0
        })
        .map(|seg| seg.cmd.vmaddr.get()..seg.cmd.vmaddr.get() + seg.cmd.vmsize.get())
        .collect()
}

/// Fails the link on the text relocations found applying relocations,
/// listed by address, and on the 32-bit pointers of an x86-64 image
/// dyld loads, which it could neither slide nor bind.
pub fn report_text_relocs<E: Target>(ctx: &Context<E>) {
    let mut found = std::mem::take(&mut *ctx.text_relocs.lock().unwrap());
    let addr = |isec: u32, off: u32| ctx.isecs[isec as usize].addr(ctx) + off as u64;
    found.sort_unstable_by_key(|&(isec, i)| {
        let sec = &ctx.isecs[isec];
        addr(isec, sec.rels(&ctx.objs[sec.file as usize])[i as usize].offset)
    });
    if !found.is_empty() {
        notice!("Illegal text-relocations:");
    }
    for &(id, i) in &found {
        let isec = &ctx.isecs[id as usize];
        let file = &ctx.objs[isec.file as usize];
        let rel = &isec.rels(file)[i as usize];
        let target = rel.target_name(ctx, file);
        notice!(
            "  text-relocation in {} to '{}'",
            isec.location(ctx, rel.offset),
            display(&target)
        );
    }
    if !found.is_empty() {
        error!("Found illegal text-relocations");
    }

    let mut pointers32 = std::mem::take(&mut *ctx.pointers32.lock().unwrap());
    pointers32.sort_unstable_by_key(|&(isec, off)| addr(isec, off));
    for (isec, off) in pointers32 {
        error!(
            "32-bit pointer used in 64-bit code in {}",
            ctx.isecs[isec as usize].location(ctx, off)
        );
    }
}

/// Lays out every segment but __LINKEDIT and gives each its address.
/// Returns the file offset past them.
fn lay_out_segments<E: Target>(ctx: &mut Context<E>) -> u64 {
    let header_seg = in_place_segment(ctx);
    let header_addr = mach_header_addr(ctx);
    let mut fileoff = 0;
    // A -preload image's mach header and load commands fill the file's
    // first pages, ahead of the segments, whose base stands for the
    // image's address.
    if ctx.args.preload {
        ctx.mach_header.hdr.addr = image_base(ctx);
        ctx.mach_header.hdr.size = mach_header_size(ctx);
        fileoff = align_to(ctx.mach_header.hdr.size, ctx.args.segment_align);
    }
    // The other segments follow the header's (or the image base), each
    // on its first section's alignment where that exceeds a page (only
    // an image no dyld maps allows one); place_segments moves them where
    // they go. The file skips as many bytes as memory does, unless a
    // segment is pinned (ld-prime).
    let mirror_gaps = ctx.args.segaddrs.is_empty();
    let mut addr = image_base(ctx);
    for seg_idx in 0..ctx.segments.len() - 1 {
        let name = ctx.segments[seg_idx].name;
        if name == b"__PAGEZERO" {
            fileoff = layout_segment(ctx, seg_idx, fileoff, 0);
            continue;
        }
        let vmaddr = if Some(name) == header_seg {
            fileoff = layout_segment(ctx, seg_idx, fileoff, header_addr);
            header_addr
        } else {
            let vmaddr = align_to(addr, segment_start_align(ctx, seg_idx));
            let gap = if mirror_gaps { vmaddr - addr } else { 0 };
            fileoff = layout_segment(ctx, seg_idx, fileoff + gap, vmaddr);
            vmaddr
        };
        addr = vmaddr + segment_span(ctx, &ctx.segments[seg_idx]);
    }
    place_segments(ctx);
    check_segment_overlaps(ctx);
    mold_common::error::checkpoint();
    fileoff
}

/// Lays out every segment but __LINKEDIT as lay_out_segments does, and
/// again until __unwind_info fits the room __TEXT leaves it (see
/// unwind_info::finish_unwind_info). Returns the file offset past them.
fn lay_out_segments_with_unwind_info<E: Target>(ctx: &mut Context<E>) -> u64 {
    loop {
        let fileoff = lay_out_segments(ctx);
        if chunks::unwind_info::finish_unwind_info(ctx) {
            return fileoff;
        }
    }
}

/// The segment holding the mach header, laid out in place at the image
/// base or its -segaddr: none in a -preload image, whose header
/// precedes every segment in the file.
fn in_place_segment<E: Target>(ctx: &Context<E>) -> Option<&'static [u8]> {
    (!ctx.args.preload).then(|| header_segment(ctx))
}

/// The room a segment takes from the segments after it: its size up to
/// its -seg_page_size, which ld-prime leaves out of the size itself
/// (the XNU x86-64 kernel starts the segment after __TEXT on a 2 MiB
/// boundary that way).
fn segment_span<E: Target>(ctx: &Context<E>, seg: &OutputSegment) -> u64 {
    align_to(seg.cmd.vmsize.get(), ctx.args.seg_page_size(seg.name))
}

/// The alignment of a segment's address: a page, or its first section's
/// alignment if greater.
fn segment_start_align<E: Target>(ctx: &Context<E>, seg_idx: usize) -> u64 {
    let first = ctx.segments[seg_idx].chunks.first().map_or(0, |&id| ctx.chunk_header(id).p2align);
    ctx.args.segment_align.max(1 << first)
}

/// Lays out a segment's chunks from file offset `fileoff` and address
/// `vmaddr`, and returns the file offset past the segment.
fn layout_segment<E: Target>(
    ctx: &mut Context<E>,
    seg_idx: usize,
    fileoff: u64,
    vmaddr: u64,
) -> u64 {
    if ctx.segments[seg_idx].name == b"__PAGEZERO" {
        let seg = &mut ctx.segments[seg_idx];
        seg.cmd.vmaddr.set(0);
        seg.cmd.vmsize.set(ctx.args.pagezero_size);
        return fileoff;
    }
    // The kernel maps a static executable's stack from nothing in the
    // file.
    if ctx.segments[seg_idx].name == b"__UNIXSTACK" {
        let seg = &mut ctx.segments[seg_idx];
        seg.cmd.vmaddr.set(vmaddr);
        seg.cmd.vmsize.set(ctx.args.stack_size);
        return fileoff;
    }

    let mut cursor = fileoff;
    let chunk_ids = ctx.segments[seg_idx].chunks.clone();
    let linkedit = ctx.segments[seg_idx].name == b"__LINKEDIT";

    // The chunks with file contents, in file order. Aligned is the
    // address; the file offset keeps its distance from it, which is no
    // multiple of the alignment where a -preload image's header pages
    // shift the file. __LINKEDIT's tables, which nothing addresses, are
    // aligned in the file.
    for &id in &chunk_ids {
        if ctx.chunk_header(id).is_zerofill() {
            continue;
        }
        let align = 1 << ctx.chunk_header(id).p2align;
        let addr = if linkedit {
            cursor = align_to(cursor, align);
            vmaddr + (cursor - fileoff)
        } else {
            align_to(vmaddr + (cursor - fileoff), align)
        };
        cursor = fileoff + (addr - vmaddr);
        let size = match id {
            ChunkId::MachHeader => mach_header_size(ctx),
            // Encoded once its segment's addresses are known, as it
            // embeds __TEXT offsets.
            ChunkId::UnwindInfo => {
                chunks::unwind_info::compute_size(ctx).max(ctx.unwind_info.min_size)
            }
            // It holds a hash of every page before it.
            ChunkId::CodeSignature => chunks::code_signature::size(ctx, cursor),
            _ => ctx.chunk_header(id).size,
        };
        let hdr = ctx.chunk_header_mut(id);
        hdr.fileoff = cursor;
        hdr.addr = addr;
        hdr.size = size;
        cursor += size;
    }

    let filesize = cursor - fileoff;
    let mut vm_end = vmaddr + filesize;

    // Zero-fill chunks occupy address space after the file-backed part
    // of the segment.
    for &id in &chunk_ids {
        let hdr = ctx.chunk_header_mut(id);
        if !hdr.is_zerofill() {
            continue;
        }
        vm_end = align_to(vm_end, 1 << hdr.p2align);
        hdr.addr = vm_end;
        hdr.fileoff = 0;
        vm_end += hdr.size;
    }

    // __LINKEDIT's file contents end exactly at the code signature;
    // other segments are padded to a page boundary in the file, and the
    // next one starts on the segment's -seg_page_size boundary (which
    // ld-prime counts in __LINKEDIT's size, there being no next one).
    let page = ctx.args.segment_align;
    let seg_page = ctx.args.seg_page_size(ctx.segments[seg_idx].name);
    let seg = &mut ctx.segments[seg_idx];
    seg.cmd.vmaddr.set(vmaddr);
    seg.cmd.fileoff.set(fileoff);
    if linkedit {
        seg.cmd.filesize.set(filesize);
        seg.cmd.vmsize.set(align_to(vm_end - vmaddr, seg_page).max(filesize));
        return fileoff + filesize;
    }
    seg.cmd.filesize.set(align_to(filesize, page));
    seg.cmd.vmsize.set(align_to(vm_end - vmaddr, page).max(seg.cmd.filesize.get()));
    fileoff + align_to(seg.cmd.filesize.get(), seg_page)
}

/// Gives every segment but __LINKEDIT its address, as ld-prime does:
///
/// - A segment -segaddr pins goes there.
/// - With -segment_order, the segments listed after a pinned one
///   follow it, one after another.
/// - The others go from the image base, in segment order, each to the
///   lowest address where it runs into no segment placed before it.
///   The segments the two rules above place count as placed only from
///   the first of them (the mach header's segment aside) on, so the
///   segments ahead of it are simply laid out one after another - into
///   a pinned one, if it is in their way. A pinned __LINKEDIT, not
///   sized yet, counts from the start, as an empty segment.
/// - Where a pinned __TEXT is no base the others float from (see
///   below), every pinned segment counts as placed from the start, and
///   a segment may follow one below the base.
fn place_segments<E: Target>(ctx: &mut Context<E>) {
    let base = image_base(ctx);
    let header_seg = in_place_segment(ctx);
    let segs = &ctx.segments[..ctx.segments.len() - 1];
    let range = |i: usize, addr: u64| addr..addr + segment_span(ctx, &segs[i]);

    // __PAGEZERO and the mach header's segment are laid out in place
    // already.
    let in_place: Vec<bool> =
        segs.iter().map(|seg| seg.name == b"__PAGEZERO" || Some(seg.name) == header_seg).collect();
    let mut addrs: Vec<Option<u64>> = (0..segs.len())
        .map(|i| {
            if in_place[i] {
                Some(segs[i].cmd.vmaddr.get())
            } else {
                ctx.args.segaddr(segs[i].name)
            }
        })
        .collect();
    for i in 1..segs.len() {
        if addrs[i].is_none()
            && ctx.args.follows_pinned_segment(segs[i].name)
            && let Some(prev) = addrs[i - 1]
        {
            let end = prev + segment_span(ctx, &segs[i - 1]);
            addrs[i] = Some(align_to(end, segment_start_align(ctx, i)));
        }
    }

    let fixed: Vec<usize> =
        (0..segs.len()).filter(|&i| !in_place[i] && addrs[i].is_some()).collect();
    // ld-prime takes the -segaddr of the mach header's segment for no
    // base address the other segments float from: in an image dyld
    // slides, unless it is a dylib's or a bundle's preferred address,
    // which ld-prime honors without chained fixups (see
    // cmdline::resolve_image_base; a PIE's it ignores).
    let detached = header_seg.is_some_and(|seg| ctx.args.segaddr(seg).is_some())
        && ctx.args.dyld_slides()
        && (ctx.args.output_type == MH_EXECUTE || ctx.args.fixup_chains);
    let first_pin = if detached { Some(0) } else { fixed.first().copied() };
    let floor = if detached { 0 } else { base };
    let header = segs.iter().position(|seg| Some(seg.name) == header_seg);
    let mut used: Vec<Range<u64>> =
        header.map(|i| range(i, segs[i].cmd.vmaddr.get())).into_iter().collect();
    if let Some(addr) = ctx.args.segaddr(b"__LINKEDIT") {
        used.push(addr..addr);
    }
    for i in 0..segs.len() {
        if first_pin == Some(i) {
            used.extend(fixed.iter().map(|&j| range(j, addrs[j].unwrap())));
        }
        if addrs[i].is_none() {
            let size = segment_span(ctx, &segs[i]);
            let align = segment_start_align(ctx, i);
            let span = lowest_free_span(base, floor, size, align, &used);
            addrs[i] = Some(span.end - size);
            used.push(span);
        }
    }

    for (i, addr) in addrs.into_iter().enumerate() {
        if !in_place[i] {
            move_segment(ctx, i, addr.unwrap());
        }
    }
}

/// Where `size` bytes go at the lowest address where they run into none
/// of the `used` ranges: `base` itself or the end of a used range above
/// `floor`, rounded up to `align`. Returns the span from that address
/// before rounding to the end, which the rounding's padding is part of.
/// An empty segment is a point no other segment may straddle, and still
/// needs an address no segment covers.
fn lowest_free_span(
    base: u64,
    floor: u64,
    size: u64,
    align: u64,
    used: &[Range<u64>],
) -> Range<u64> {
    let is_free = |span: &Range<u64>| {
        used.iter().all(|r| r.end <= span.start || span.end.max(span.start + 1) <= r.start)
    };
    std::iter::once(base)
        .chain(used.iter().map(|r| r.end).filter(|&end| end > floor))
        .map(|start| start..align_to(start, align) + size)
        .filter(is_free)
        .min_by_key(|span| span.start)
        .unwrap()
}

/// Moves a laid-out segment to `addr`.
fn move_segment<E: Target>(ctx: &mut Context<E>, seg_idx: usize, addr: u64) {
    let delta = addr.wrapping_sub(ctx.segments[seg_idx].cmd.vmaddr.get());
    ctx.segments[seg_idx].cmd.vmaddr.set(addr);
    for i in 0..ctx.segments[seg_idx].chunks.len() {
        let id = ctx.segments[seg_idx].chunks[i];
        let hdr = ctx.chunk_header_mut(id);
        hdr.addr = hdr.addr.wrapping_add(delta);
    }
}

/// Refuses segments that overlap once placed (see place_segments),
/// which only -segaddr pins (or an -image_base inside __PAGEZERO) can
/// make. Left out are empty segments and __LINKEDIT, sized last.
fn check_segment_overlaps<E: Target>(ctx: &Context<E>) {
    let segs = &ctx.segments[..ctx.segments.len() - 1];
    let span =
        |i: usize| segs[i].cmd.vmaddr.get()..segs[i].cmd.vmaddr.get() + segs[i].cmd.vmsize.get();
    for i in 0..segs.len() {
        for j in i + 1..segs.len() {
            let (a, b) = (span(i), span(j));
            if !a.is_empty() && !b.is_empty() && a.start < b.end && b.start < a.end {
                error!(
                    "custom segments overlap: {}({:#x}-{:#x}) {}({:#x}-{:#x})",
                    display(segs[i].name),
                    a.start,
                    a.end,
                    display(segs[j].name),
                    b.start,
                    b.end
                );
                return;
            }
        }
    }
}

/// Checks the segments and their sections before __LINKEDIT is laid
/// out, reporting the first error. In an image dyld slides, a segment
/// must not be below the one before it, nor a pinned __LINKEDIT below
/// the last. A section's file offset is 32 bits, and so its segment's
/// end: a section that ends past that is refused - in a segment that
/// ends at 4 GiB, which a -segalign of 2 GiB gives one, and in any with
/// a -segalign of 0, which leaves every segment empty. And a section
/// named __thread_data or __thread_bss, in any segment, is part of the
/// template dyld copies for each thread, which the variables' offsets
/// count from: one its first member doesn't type as thread-local data
/// is refused, as is a section of the template that doesn't follow the
/// one before, as a rename or a symbol move to another segment leaves
/// them (dyld copies the template as one block).
fn check_segments<E: Target>(ctx: &Context<E>) {
    let slides = ctx.args.dyld_slides();
    let (linkedit, segs) = ctx.segments.split_last().unwrap();
    // The last section of the template seen, with its place in the walk.
    let mut template: Option<(usize, &ChunkHeader)> = None;
    let mut nsects = 0;
    for (i, seg) in segs.iter().enumerate() {
        if slides && i > 0 && seg.cmd.vmaddr.get() < segs[i - 1].cmd.vmaddr.get() {
            error!("segment {} address is out of order", display(seg.name));
            return;
        }
        let seg_end = (seg.cmd.fileoff.get() + seg.cmd.filesize.get()) as u32;
        for hdr in seg.chunks.iter().map(|&id| ctx.chunk_header(id)).filter(|hdr| hdr.is_sect) {
            if !hdr.is_zerofill() && hdr.fileoff + hdr.size > seg_end as u64 {
                error!(
                    "section {},{} file end ({}) goes past the segment end ({seg_end}) ",
                    display(hdr.segname),
                    display(hdr.sectname),
                    hdr.fileoff + hdr.size
                );
                return;
            }
            if matches!(hdr.sectname, b"__thread_data" | b"__thread_bss") && !hdr.is_thread_local()
            {
                error!(
                    "Missing TLV section flags in {},{}",
                    display(hdr.segname),
                    display(hdr.sectname)
                );
                return;
            }
            if hdr.is_thread_local() {
                if let Some((n, prev)) = template
                    && n + 1 != nsects
                {
                    error!(
                        "TLV sections must be contiguous, but {},{} - {},{} aren't",
                        display(prev.segname),
                        display(prev.sectname),
                        display(hdr.segname),
                        display(hdr.sectname)
                    );
                    return;
                }
                template = Some((nsects, hdr));
            }
            nsects += 1;
        }
    }
    if slides
        && let (Some(addr), Some(last)) = (ctx.args.segaddr(linkedit.name), segs.last())
        && addr < last.cmd.vmaddr.get()
    {
        error!("segment {} address is out of order", display(linkedit.name));
    }
}

/// __LINKEDIT goes where -segaddr pins it. Otherwise, in an image dyld
/// slides, it goes above every other segment, and in one that stays
/// where it was linked to the lowest address from the image base where
/// it fits, as any other segment would - which, with no segment pinned,
/// is above them too (a gap a segment's alignment left is no room).
fn place_linkedit<E: Target>(ctx: &mut Context<E>) {
    let linkedit = ctx.segments.len() - 1;
    let others = &ctx.segments[..linkedit];
    let addr = if let Some(addr) = ctx.args.segaddr(b"__LINKEDIT") {
        addr
    } else if ctx.args.dyld_slides() || ctx.args.segaddrs.is_empty() {
        others.iter().map(|seg| seg.cmd.vmaddr.get() + segment_span(ctx, seg)).max().unwrap_or(0)
    } else {
        let used: Vec<Range<u64>> = others
            .iter()
            .map(|seg| seg.cmd.vmaddr.get()..seg.cmd.vmaddr.get() + segment_span(ctx, seg))
            .collect();
        let size = ctx.segments[linkedit].cmd.vmsize;
        let base = image_base(ctx);
        lowest_free_span(base, base, size.get(), ctx.args.segment_align, &used).start
    };
    move_segment(ctx, linkedit, addr);
}

/// Builds the __LINKEDIT tables, once every other address is final
/// (the symbol table needs none at all). They are independent of one
/// another, so they build as one parallel task group; layout_segment
/// then places each by the size its contents give it.
fn build_linkedit_tables<E: Target>(ctx: &mut Context<E>) {
    let shared = &*ctx;
    let ((symtab, trie), (fixups, (starts, (dice, split)))) = rayon::join(
        || {
            let globals = sorted_globals(shared);
            rayon::join(
                || {
                    let _t = shared.timer("symtab");
                    chunks::symtab::create_output_symtab(shared, &globals)
                },
                || {
                    let _t = shared.timer("trie_encode");
                    chunks::export_trie::encode_export_trie(shared, &globals)
                },
            )
        },
        || {
            rayon::join(
                || build_fixups(shared),
                || {
                    rayon::join(
                        || {
                            let _t = shared.timer("function_starts");
                            chunks::function_starts::construct(shared)
                        },
                        || {
                            let _t = shared.timer("data_in_code");
                            let dice = chunks::data_in_code::construct(shared, |hdr| hdr.fileoff);
                            (dice, chunks::split_info::construct(shared))
                        },
                    )
                },
            )
        },
    );

    ctx.symtab = symtab;
    ctx.symtab.hdr.size = (ctx.symtab.len() * size_of::<MachSym>()) as u64;
    ctx.strtab.hdr.size = ctx.symtab.strtab_size as u64;
    ctx.data_in_code.hdr.size = (dice.len() * 8) as u64;
    ctx.data_in_code.entries = dice;
    ctx.split_info.hdr.size = split.len() as u64;
    ctx.split_info.contents = split;
    match fixups {
        Fixups::Chained((contents, fixups, imports, ordinals)) => {
            let sec = &mut ctx.chained_fixups;
            sec.hdr.size = contents.len() as u64;
            sec.contents = contents;
            sec.fixups = fixups;
            sec.imports = imports;
            sec.ordinals = ordinals;
        }
        Fixups::Classic { rebase, bind, weak_bind, lazy_bind, lazy_offsets } => {
            // An image laid out for chains falls back to these.
            ctx.chained_fixups.disabled = ctx.args.fixup_chains;
            ctx.rebase_info.hdr.size = rebase.len() as u64;
            ctx.rebase_info.contents = rebase;
            ctx.bind_info.hdr.size = bind.len() as u64;
            ctx.bind_info.contents = bind;
            ctx.weak_bind_info.hdr.size = weak_bind.len() as u64;
            ctx.weak_bind_info.contents = weak_bind;
            ctx.lazy_bind_info.hdr.size = lazy_bind.len() as u64;
            ctx.lazy_bind_info.contents = lazy_bind;
            ctx.lazy_bind_info.offsets = lazy_offsets;
        }
    }
    ctx.function_starts.hdr.size = starts.len() as u64;
    ctx.function_starts.contents = starts;
    ctx.export_trie.hdr.size = trie.len() as u64;
    ctx.export_trie.contents = trie;
    // The relocations of an image no dyld loads (LC_DYSYMTAB's): a
    // -static -pie image's local ones, and a kext's local and external
    // ones.
    if ctx.chunks.contains(&ChunkId::LocalRelocs) {
        chunks::local_relocs::construct(ctx);
    }
    if ctx.chunks.contains(&ChunkId::ExternRelocs) {
        chunks::extern_relocs::construct(ctx);
    }
    if ctx.chunks.contains(&ChunkId::MergeableRecord) {
        let _t = ctx.timer("mergeable_record");
        crate::make_mergeable::construct(ctx);
    }
}

/// The defined globals the output keeps, sorted by name, which both the
/// symbol table and the export trie list: sorted once for the two, as a
/// debug link has hundreds of thousands of long mangled names.
fn sorted_globals<E: Target>(ctx: &Context<E>) -> Vec<SymbolId> {
    let _t = ctx.timer("globals_sort");
    let mut globals: Vec<SymbolId> = (0..ctx.symbols.syms.len() as SymbolId)
        .into_par_iter()
        .filter(|&id| {
            let sym = &ctx.symbols[id];
            sym.is_extern()
                && !sym.is_private_extern()
                && matches!(sym.file(), Some(FileId::Obj(_)))
                && crate::dead_strip::is_live_definition(ctx, sym)
        })
        .collect();
    globals.par_sort_by_cached_key(|&id| chunks::symtab::name_sort_key(ctx.symbols[id].name()));
    globals
}

/// The fixups dyld applies, as __LINKEDIT encodes them: chained, or the
/// classic dyld opcodes (with the offsets of the lazy binds in theirs).
enum Fixups {
    Chained(chunks::chained_fixups::ChainedFixups),
    Classic {
        rebase: Vec<u8>,
        bind: Vec<u8>,
        weak_bind: Vec<u8>,
        lazy_bind: Vec<u8>,
        lazy_offsets: Vec<u32>,
    },
}

/// Encodes the fixups: chained if the image uses chained fixups and
/// every pointer suits them (see build_chained_fixups), else as the
/// classic dyld opcodes.
fn build_fixups<E: Target>(ctx: &Context<E>) -> Fixups {
    if ctx.use_chained_fixups() {
        let _t = ctx.timer("chained_fixups");
        if let Some(chained) = chunks::chained_fixups::build_chained_fixups(ctx) {
            return Fixups::Chained(chained);
        }
    } else {
        chunks::chained_fixups::check_classic_pointers(ctx);
    }
    let (rebase, bind) = rayon::join(
        || {
            let _t = ctx.timer("rebase_info");
            chunks::rebase_info::construct(ctx)
        },
        || {
            let _t = ctx.timer("bind_info");
            chunks::bind_info::construct(ctx)
        },
    );
    let (lazy_bind, lazy_offsets) = chunks::lazy_bind_info::construct(ctx);
    let weak_bind = chunks::weak_bind_info::construct(ctx);
    Fixups::Classic { rebase, bind, weak_bind, lazy_bind, lazy_offsets }
}

/// Reports an entry point symbol that is undefined (see
/// chunks::entry_addr).
pub fn check_entry_point<E: Target>(ctx: &Context<E>) {
    if !ctx.args.has_entry_point() {
        return;
    }
    match ctx.entry_symbol() {
        Some(id) if ctx.symbols[id].is_imported() || ctx.symbols[id].is_defined() => {}
        _ => {
            error!(
                "undefined symbol for entry point: {}",
                crate::symbol::display_name(&ctx.args.entry)
            )
        }
    }
}

/// Flags an entry point that resolved to a dylib export for the stub
/// that LC_MAIN will name, which scan_relocations makes with the stubs
/// of the branch targets.
pub fn add_entry_stub<E: Target>(ctx: &mut Context<E>) {
    if let Some(id) = ctx.entry_symbol()
        && ctx.symbols[id].is_imported()
    {
        ctx.symbols[id].add_flags(NEEDS_STUB);
    }
}

/// Writes the build ID into the header's LC_UUID, and returns the
/// SHA256 hash of every 4KiB page before the code signature at
/// `sig_start`, which the signature is made of.
///
/// The build ID is the first 16 bytes of a SHA256 over the page hashes,
/// so an output with the same contents gets the same ID. Its version
/// and variant bits mark it as a version-3 UUID, the kind made by
/// hashing. -random_uuid writes a random UUID instead, before anything
/// is hashed, and -no_uuid leaves LC_UUID out. The pages are hashed
/// only if the build ID or the signature needs them.
///
/// Deriving the build ID from the page hashes reads the contents once.
/// As the signature covers the header, which holds the build ID, the
/// pages are hashed while the LC_UUID field is still zero, and once the
/// build ID is in, the pages the header spans are hashed again for the
/// signature. The build ID thus depends only on the contents before the
/// signature, not on the signature blob (whose identifier is the
/// output's basename), and an unsigned output's is derived the same
/// way.
pub fn write_build_id<E: Target>(
    ctx: &Context<E>,
    buf: &mut [u8],
    sig_start: usize,
) -> Vec<[u8; 32]> {
    let set_uuid = |uuid: uuid::Uuid, buf: &mut [u8]| {
        *ctx.uuid.lock().unwrap() = uuid.into_bytes();
        chunks::write_uuid(ctx, buf);
    };
    let hashed_id = ctx.args.uuid && !ctx.args.random_uuid;
    if ctx.args.uuid && ctx.args.random_uuid {
        set_uuid(uuid::Uuid::new_v4(), buf);
    }
    let mut hashes: Vec<[u8; 32]> = Vec::new();
    if hashed_id || ctx.args.adhoc_codesign {
        let _t = ctx.timer("page_hashes");
        hashes = chunks::code_signature::page_hashes(&buf[..sig_start]);
    }
    if hashed_id {
        let _t = ctx.timer("uuid");
        // The build system's salt goes in first (see Args::uuid_salt).
        let mut flat: Vec<u8> = ctx.args.uuid_salt.clone();
        flat.extend(hashes.concat());
        let hash = sha2::Sha256::digest(&flat);
        let bytes = hash[..16].try_into().unwrap();
        set_uuid(uuid::Builder::from_md5_bytes(bytes).into_uuid(), buf);
        let hdr_end = ctx.mach_header.hdr.size as usize;
        chunks::code_signature::rehash_pages(&buf[..sig_start], &mut hashes, 0..hdr_end);
    }
    hashes
}

/// ld64's -print_statistics reports its phase times and memory to
/// stderr; ours reports the pass timers and the sizes that drive them.
pub fn show_stats<E: Target>(ctx: &Context<E>) {
    if ctx.args.perf {
        ctx.timers.print(&mut std::io::stderr());
        eprintln!(
            "  objects: {} alive of {}; dylibs: {}; output: {} bytes; workers: {}",
            ctx.objs
                .iter()
                .enumerate()
                .filter(|(i, o)| o.is_reachable && !ctx.is_internal(*i))
                .count(),
            ctx.objs.len() - 1,
            ctx.dylibs.len(),
            ctx.output_size,
            rayon::current_num_threads(),
        );
    }
}

#[test]
fn weak_redirects_commit_only_independent_pairs() {
    let mut isecs = InputSections::default();
    for _ in 0..6 {
        isecs.push(InputSection::new(0, 1, 0, 1, &[]));
    }
    isecs[0u32].replacement = 1;
    let snapshot = |v: &InputSections| v.iter().map(|s| s.replacement).collect::<Vec<_>>();
    let before = snapshot(&isecs);
    // Conflicts and chains need the ordered fallback. Neither may
    // leave a partial redirect behind, even on an unrelated member.
    for pair in [(1, 3), (2, 3), (2, 0)] {
        assert!(!redirect_weak_defs(&mut isecs, &[vec![(0, 2), (4, 5)], vec![pair]]));
        assert_eq!(snapshot(&isecs), before);
    }
    assert!(redirect_weak_defs(&mut isecs, &[vec![(0, 2), (4, 5)], vec![(1, 2), (3, 2)]]));
    assert_eq!(isecs.resolve(0), 2);
    assert_eq!(isecs.resolve(3), 2);
    assert_eq!(isecs.resolve(4), 5);
}
