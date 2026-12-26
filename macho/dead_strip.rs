//! This file implements dead stripping (-dead_strip), Mach-O's equivalent
//! of the ELF linkers' --gc-sections: it removes the code and data that
//! nothing live refers to.
//!
//! The difference is the unit it removes. An ELF linker removes whole input
//! sections, so it relies on the compiler's -ffunction-sections to put each
//! function in a section of its own. A Mach-O object file instead has a
//! few large sections, and the linker splits each section at its symbols
//! into subsections, one per function or variable, if the object file
//! allows that with MH_SUBSECTIONS_VIA_SYMBOLS, as clang's do. Dead
//! stripping removes subsections.
//!
//! As with --gc-sections, the linker marks everything reachable from a set
//! of roots by following relocations, and removes the rest. The roots are
//! the entry point, the symbols the output exports, the symbols the command
//! line names (-u and the like), the startup and exit functions, and what
//! the object files mark to be kept (no-dead-strip sections and symbols).
//! The code and data of an object file that doesn't allow splitting are
//! kept, as the linker can't tell where its functions end. A function's
//! unwind information counts as references, so a live function keeps its
//! exception table (LSDA) and personality function. A section marked
//! live-support (S_ATTR_LIVE_SUPPORT) lives only if it refers to something
//! live.
//!
//! The macOS linker also strips dead code unasked in an executable or a
//! .dylib of code that LTO compiled, to find what LTO must keep (see
//! strips_dead_code and native_refs_before_lto).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

use mold_common::bytes::display;
use mold_common::notice;
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::init_offsets::InitFunc;
use crate::context::Context;
use crate::input_files::{FileId, is_literal_section};
use crate::input_sections::{InputSection, RelocTarget};
use crate::macho::*;
use crate::symbol::{Symbol, SymbolId};

/// Whether the link strips dead code: under -dead_strip, or - as
/// ld-prime does unasked - in a final image of code LTO compiled,
/// executable or not, which it walks as dead stripping does to find
/// what LTO must preserve (see native_refs_before_lto). That strip
/// leaves the imports only stripped code used in the symbol table,
/// unbound, and the map lists nothing it removed.
pub fn strips_dead_code<E: Target>(ctx: &Context<E>) -> bool {
    ctx.args.dead_strip || (!ctx.args.relocatable && !ctx.lto_inputs.is_empty())
}

/// Removes subsections that are not reachable from the roots: the entry
/// point, exported symbols (for a dylib), and everything the format
/// requires to stay (initializers, no-dead-strip sections and symbols).
/// Reachability follows relocations and unwind-info edges.
pub fn strip_dead_code<E: Target>(ctx: &mut Context<E>) {
    // Merged literals and rewritten ObjC data stand in for the
    // subsections they replaced; roots and edges are marked through to
    // the replacement.
    let redirects: Vec<usize> =
        (0..ctx.isecs.len()).into_par_iter().map(|i| ctx.isecs.resolve(i)).collect();
    let redirects = &redirects;

    // The set of live sections is order-independent, which lets the
    // walk run on all cores; -why_live, which wants to know what made
    // each subsection live, walks serially instead.
    let mut why = (!ctx.args.why_live.is_empty()).then(|| vec![Why::Dead; ctx.isecs.len()]);
    let is_root = |_, sym: &Symbol| is_symbol_root(ctx, sym);
    let roots = collect_root_set(ctx, redirects, is_root, why.as_deref_mut());

    // Recompute symbol uses as we follow live relocations. The walk
    // before LTO must leave the symbol flags alone.
    ctx.symbols.syms.par_iter_mut().for_each(|sym| sym.set_used(false));
    match why.as_deref_mut() {
        None => mark::<_, true>(ctx, redirects, &roots),
        Some(why) => walk::<_, true>(ctx, redirects, roots, Some(why)),
    }

    mark_live_support::<_, true>(ctx, redirects, why.as_deref_mut());
    sweep(ctx);
    if let Some(why) = &why {
        print_why_live(ctx, redirects, why);
    }
}

/// Why a subsection is a dead-strip root, as -why_live says.
#[derive(Clone, Copy)]
enum Root {
    /// It defines the entry point, a -u symbol or an -alias base.
    Undefined,
    /// It defines an exported symbol.
    Export,
    /// The format keeps it (see should_keep), or a no-dead-strip
    /// symbol it defines.
    Kept,
    /// An initializer __init_offsets runs.
    Initializer,
    /// A live-support subsection referring to live code (see
    /// mark_live_support).
    LiveSupport,
}

impl Root {
    fn name(self) -> &'static str {
        match self {
            Self::Undefined => "root: the entry point, -u or -alias",
            Self::Export => "root: exported",
            Self::Kept => "root: never dead-stripped",
            Self::Initializer => "root: an initializer",
            Self::LiveSupport => "root: live support of live code",
        }
    }
}

/// What made a subsection live, for -why_live: nothing yet, a root's
/// reason, or the subsection whose reference first reached it.
#[derive(Clone, Copy)]
enum Why {
    Dead,
    Root(Root),
    From(u32),
}

/// Whether a symbol makes its subsection a root: a no-dead-strip
/// symbol, or an export dead stripping keeps.
pub(crate) fn is_symbol_root<E: Target>(ctx: &Context<E>, sym: &Symbol) -> bool {
    sym.no_dead_strip()
        || (sym.is_extern()
            && !sym.is_private_extern()
            && sym.is_defined()
            && keeps_export(ctx, sym.name()))
}

/// Whether a definition survived dead stripping. An absolute symbol
/// has no subsection to mark, so check its roots and the references
/// from live code directly. The linker's own sectionless symbols
/// describe the layout and stay in the image.
pub fn is_live_definition<E: Target>(ctx: &Context<E>, sym: &Symbol) -> bool {
    if let Some(i) = sym.input_section() {
        return ctx.isecs[ctx.isecs.resolve(i as usize)].is_alive();
    }
    !strips_dead_code(ctx) || !sym.is_absolute(ctx) || sym.is_used() || is_symbol_root(ctx, sym)
}

/// The symbols the command line names, which the link must define and
/// dead stripping keeps: the -u ones (and those the options that add to
/// them name), the entry point and the bases of -alias - ld-prime's
/// initial undefines.
pub(crate) fn initial_undefines<E: Target>(ctx: &Context<E>) -> impl Iterator<Item = SymbolId> {
    ctx.args.command_line_symbols().filter_map(|name| ctx.symbols.lookup(name))
}

/// Sections the format keeps regardless of references: initializers
/// and terminators, and no-dead-strip sections (the ObjC image info
/// has no subsections: the link makes its own, see
/// input_files::is_objc_image_info; an __objc_imageinfo of another
/// segment than __DATA is any section to ld-prime, which strips it). So
/// is every section of an object without MH_SUBSECTIONS_VIA_SYMBOLS
/// that ld64 splits at symbols: it cannot tell where such a subsection
/// ends, so it treats the object as one huge subsection. Sections it
/// splits by content (literals, CFStrings, class references,
/// thread-local variable descriptors) are stripped as usual. ld-prime
/// strips a class reference nothing uses although clang marks
/// __objc_classrefs no-dead-strip (it keeps unused selector
/// references).
fn should_keep<E: Target>(ctx: &Context<E>, isec: &InputSection) -> bool {
    let hdr = isec.hdr(&ctx.objs[isec.file as usize]);
    matches!(hdr.section_type(), S_MOD_INIT_FUNC_POINTERS | S_MOD_TERM_FUNC_POINTERS)
        || hdr.section_type() == S_INIT_FUNC_OFFSETS
        || (hdr.flags.get() & S_ATTR_NO_DEAD_STRIP != 0
            && !(hdr.segname() == b"__DATA" && hdr.sectname() == b"__objc_classrefs"))
        || (!ctx.objs[isec.file as usize].subsections_via_symbols
            && !is_literal_section(hdr)
            && hdr.section_type() != S_THREAD_LOCAL_VARIABLES)
}

/// Marks the roots and returns them: the sections the format keeps,
/// those defining a symbol `is_root` takes (a no-dead-strip one or an
/// export), and those of the initializers and initial undefines. They
/// are found on all cores; marking stays serial (it is a handful of
/// sections). Under -why_live, `why` gets each root's reason.
fn collect_root_set<E: Target>(
    ctx: &Context<E>,
    redirects: &[usize],
    is_root: impl Fn(SymbolId, &Symbol) -> bool + Sync,
    mut why: Option<&mut [Why]>,
) -> Vec<usize> {
    let mut roots = Vec::new();
    // Liveness is marked in place, on the section's atomic visited bit
    // (mold's IS_VISITED), rather than in side arrays copied back at
    // the end.
    let explain = why.is_some();
    let mut enqueue = |id: usize, root: Root| {
        let id = redirects[id];
        if ctx.isecs[id].visit() {
            roots.push(id);
            if let Some(why) = why.as_deref_mut() {
                why[id] = Why::Root(root);
            }
        }
    };

    // Sections of dead archive members are not part of the link at all
    // and must not be resurrected.
    let sections: Vec<usize> = ctx
        .isecs
        .par_iter()
        .enumerate()
        .filter(|(_, isec)| isec.is_alive() && should_keep(ctx, isec))
        .map(|(id, _)| id)
        .collect();
    for id in sections {
        enqueue(id, Root::Kept);
    }

    // Initializers converted to __init_offsets are roots; their source
    // sections are gone.
    for &func in &ctx.init_offsets.init_funcs {
        if let InitFunc::Local(isec, _) = func {
            enqueue(isec, Root::Initializer);
        }
    }

    // Sections defining a no-dead-strip or an exported symbol - in the
    // link: an archive member left unloaded keeps its local symbols
    // (`__attribute__((used))` ones are no-dead-strip), but none of its
    // sections.
    let mut syms: Vec<(usize, Root)> = ctx
        .symbols
        .syms
        .par_iter()
        .enumerate()
        .filter(|&(id, sym)| is_root(id as SymbolId, sym))
        .filter_map(|(_, sym)| {
            let root = if sym.no_dead_strip() { Root::Kept } else { Root::Export };
            let isec = sym.input_section()? as usize;
            ctx.isecs[isec].is_alive().then_some((isec, root))
        })
        .collect();
    // The serial -why_live walk reports the first chain it follows.
    // Visit roots in input subsection order, preferring a no-dead-strip
    // entry if a subsection also defines an exported name.
    if explain {
        syms.sort_unstable_by_key(|&(i, why)| (i, matches!(why, Root::Export)));
    }
    for (id, root) in syms {
        enqueue(id, root);
    }

    // -u retains the symbol's subsection as well as extracting its
    // containing archive member. It may name a private external,
    // unlike an export root.
    for id in initial_undefines(ctx) {
        if let Some(isec) = ctx.symbols[id].input_section() {
            enqueue(isec as usize, Root::Undefined);
        }
    }

    // Legacy LINKEDIT's stub helper entries jump to crt1.o's
    // dyld_stub_binding_helper, which ld-prime keeps wherever imports
    // bind lazily, whether any stub needs it or not.
    if ctx.args.legacy_linkedit
        && ctx.args.lazy_binding
        && let Some(id) = ctx.symbols.lookup(b"dyld_stub_binding_helper")
        && let Some(isec) = ctx.symbols[id].input_section()
    {
        enqueue(isec as usize, Root::Kept);
    }
    roots
}

/// The symbols live Mach-O code refers to before LTO, as ld-prime finds
/// them to tell libLTO what to preserve: it walks the subsections as
/// dead stripping does - in any link with bitcode, -dead_strip or not -
/// from the same roots, each bitcode file's "internal" node among them,
/// which stands for its module's code and refers to every symbol the
/// module does. A bitcode definition is a node that refers to that
/// one. So native code that only bitcode, a root or another such
/// function reaches counts, and code nothing does (a hidden helper no
/// one calls) doesn't. The export lists have hidden nothing yet; the
/// roots go by them, as `exported` says (see lto::exported_before_lto).
pub fn native_refs_before_lto<E: Target>(
    ctx: &Context<E>,
    exported: impl Fn(SymbolId) -> bool + Sync,
) -> Vec<AtomicBool> {
    let redirects: Vec<usize> =
        (0..ctx.isecs.len()).into_par_iter().map(|i| ctx.isecs.resolve(i)).collect();
    let is_root = |id: SymbolId, sym: &Symbol| sym.no_dead_strip() || exported(id);
    let mut roots = collect_root_set(ctx, &redirects, is_root, None);
    let mut enqueue = |id: SymbolId| {
        if let Some(isec) = ctx.symbols[id].input_section()
            && ctx.isecs[redirects[isec as usize]].visit()
        {
            roots.push(redirects[isec as usize]);
        }
    };
    for module in &ctx.lto_modules {
        let obj = &ctx.objs[module.obj];
        if !obj.is_reachable {
            continue;
        }
        for (msym, &id) in obj.mach_syms.iter().zip(&obj.symbols) {
            if msym.ty() == N_UNDF {
                enqueue(id);
            }
        }
    }
    // An N_INDR has no address yet. Its target may be bitcode itself,
    // or native code whose references the walk must follow.
    let mut refs: Vec<AtomicBool> =
        (0..ctx.symbols.syms.len()).map(|_| AtomicBool::new(false)).collect();
    for obj in ctx.objs.iter().filter(|obj| obj.is_reachable) {
        for &(_, target) in &obj.aliases {
            *refs[target as usize].get_mut() = true;
            enqueue(target);
        }
    }
    mark::<_, false>(ctx, &redirects, &roots);
    mark_live_support::<_, false>(ctx, &redirects, None);

    ctx.isecs.par_iter().enumerate().for_each(|(id, isec)| {
        if !isec.is_visited() {
            return;
        }
        isec.unmark_visited();
        let file = &ctx.objs[isec.file as usize];
        let mark = |sym: SymbolId| refs[sym as usize].store(true, Ordering::Relaxed);
        for rel in isec.rels(file) {
            if let Some(sym) = rel.sym(file) {
                mark(sym);
            }
        }
        for_each_unwind_edge(ctx, id, |_| {}, mark);
    });
    refs
}

/// Whether dead stripping keeps an export named `name`: every one of a
/// dylib or bundle, and of an executable those an export list names, or
/// all its globals with -export_dynamic (but not a -preload image's,
/// which ld-prime still strips).
pub fn keeps_export<E: Target>(ctx: &Context<E>, name: &[u8]) -> bool {
    ctx.args.output_type != MH_EXECUTE
        || (ctx.args.export_dynamic && !ctx.args.preload)
        || (ctx.args.exported_symbols.as_ref()).is_some_and(|exported| exported.find(name) != -1)
}

/// Calls `f` with each subsection that subsection `id` references:
/// its relocation targets and, via its compact-unwind record range,
/// its LSDAs and personality routine, so a live function keeps them
/// alive.
#[inline]
fn for_each_edge<E: Target, const MARK_USED: bool>(
    ctx: &Context<E>,
    id: usize,
    mut f: impl FnMut(usize),
) {
    let isec = &ctx.isecs[id];
    let file = &ctx.objs[isec.file as usize];
    let mark_used = MARK_USED && isec.is_emitted();
    for rel in isec.rels(file) {
        match rel.target() {
            RelocTarget::Sym(idx) => {
                let sym = &ctx.symbols[file.symbols[idx as usize]];
                if mark_used {
                    sym.mark_used();
                }
                if let Some(target) = sym.input_section() {
                    f(target as usize);
                }
            }
            RelocTarget::Section(target) => f(target as usize),
        }
    }
    for_each_unwind_edge(ctx, id, f, |_| {});
}

/// Visit the LSDA and personality subsections and the symbol naming
/// the personality. A bitcode definition has no subsection before LTO,
/// but its name must still be passed to libLTO for preservation.
#[inline]
fn for_each_unwind_edge<E: Target>(
    ctx: &Context<E>,
    id: usize,
    mut section: impl FnMut(usize),
    mut symbol: impl FnMut(SymbolId),
) {
    let isec = &ctx.isecs[id];
    let recs = isec.unwind_offset as usize..(isec.unwind_offset + isec.nunwind) as usize;
    for rec in &ctx.unwind_records[recs] {
        if let Some((lsda, _)) = rec.lsda() {
            section(lsda);
        }
        let mut personality = rec.personality();
        if let Some(fde) = rec.fde() {
            if let Some((lsda, _)) = ctx.fdes[fde].lsda {
                section(lsda as usize);
            }
            personality = personality.or(ctx.cies[ctx.fdes[fde].cie as usize].personality);
        }
        if let Some(p) = personality {
            symbol(p);
            if let Some(target) = ctx.symbols[p].input_section() {
                section(target as usize);
            }
        }
    }
}

const GC_BATCH: usize = 16;

/// Marks what subsection `id` references. Recurses for a few levels
/// before queueing more work in `next` so that we do not create a
/// rayon task for every edge.
fn visit_section<E: Target, const MARK_USED: bool>(
    ctx: &Context<E>,
    redirects: &[usize],
    id: usize,
    depth: usize,
    next: &mut Vec<usize>,
) {
    // Read all the edges before recursing into any: recursing midway
    // through the relocations evicts them and costs a few percent more
    // CPU on a large link.
    let mut targets = Vec::new();
    for_each_edge::<_, MARK_USED>(ctx, id, |target| targets.push(target));
    for target in targets {
        let target = redirects[target];
        if ctx.isecs[target].visit() {
            if depth < 3 {
                visit_section::<_, MARK_USED>(ctx, redirects, target, depth + 1, next);
            } else {
                next.push(target);
            }
        }
    }
}

/// Visits marked sections and publishes newly found work in batches.
/// Batching preserves dynamic load balancing while amortizing rayon
/// task allocation.
fn visit_batch<'s, E: Target, const MARK_USED: bool>(
    ctx: &'s Context<E>,
    redirects: &'s [usize],
    batch: &[usize],
    scope: &rayon::Scope<'s>,
) {
    let mut next = Vec::with_capacity(GC_BATCH);
    for &id in batch {
        visit_section::<_, MARK_USED>(ctx, redirects, id, 0, &mut next);
        if next.len() >= GC_BATCH {
            let found = std::mem::replace(&mut next, Vec::with_capacity(GC_BATCH));
            scope.spawn(move |scope| visit_batch::<_, MARK_USED>(ctx, redirects, &found, scope));
        }
    }
    if !next.is_empty() {
        scope.spawn(move |scope| visit_batch::<_, MARK_USED>(ctx, redirects, &next, scope));
    }
}

/// Marks everything reachable from the roots. mold's gc-sections marks
/// with a work-stealing task pool, not synchronous frontier rounds:
/// each visit follows edges up to three levels inline and banks the
/// rest in small batches that spawn as tasks (rayon tasks are heavier
/// than TBB feeder items, so batches of 16 amortize them). Unoptimized
/// debug code has deep call chains, which starve round-based marking;
/// dynamic tasks keep every core fed regardless of graph depth.
fn mark<E: Target, const MARK_USED: bool>(ctx: &Context<E>, redirects: &[usize], roots: &[usize]) {
    rayon::scope(|scope| {
        roots
            .par_chunks(GC_BATCH)
            .for_each(|batch| visit_batch::<_, MARK_USED>(ctx, redirects, batch, scope));
    });
}

/// The serial walk from the marked sections in `queue`, breadth first:
/// for what a live-support subsection keeps, and under -why_live for
/// everything, noting in `why` the subsection that first reaches each
/// one.
fn walk<E: Target, const MARK_USED: bool>(
    ctx: &Context<E>,
    redirects: &[usize],
    queue: Vec<usize>,
    mut why: Option<&mut [Why]>,
) {
    let mut queue = VecDeque::from(queue);
    while let Some(id) = queue.pop_front() {
        for_each_edge::<_, MARK_USED>(ctx, id, |target| {
            let target = redirects[target];
            if ctx.isecs[target].visit() {
                if let Some(why) = why.as_deref_mut() {
                    why[target] = Why::From(id as u32);
                }
                queue.push_back(target);
            }
        });
    }
}

/// A live-support subsection (S_ATTR_LIVE_SUPPORT) lives only if it
/// references a live subsection, and then keeps what it references.
/// They are checked once, in input order, after what the roots reach
/// is marked, so one that only a later live-support subsection would
/// make live stays dead, as with ld64.
fn mark_live_support<E: Target, const MARK_USED: bool>(
    ctx: &Context<E>,
    redirects: &[usize],
    mut why: Option<&mut [Why]>,
) {
    let live_support: Vec<usize> = ctx
        .isecs
        .par_iter()
        .enumerate()
        .filter(|(_, isec)| {
            isec.is_alive()
                && isec.hdr(&ctx.objs[isec.file as usize]).flags.get() & S_ATTR_LIVE_SUPPORT != 0
        })
        .map(|(id, _)| id)
        .collect();

    for id in live_support {
        let mut references_live = false;
        // A probe alone must not keep an import alive.
        for_each_edge::<_, false>(ctx, id, |target| {
            references_live |= ctx.isecs[redirects[target]].is_visited();
        });
        let id = redirects[id];
        if references_live && ctx.isecs[id].visit() {
            if let Some(why) = why.as_deref_mut() {
                why[id] = Why::Root(Root::LiveSupport);
            }
            walk::<_, MARK_USED>(ctx, redirects, vec![id], why.as_deref_mut());
        }
    }
}

/// Kill unreachable subsections and record the symbol uses that do
/// not come from ordinary relocations.
fn sweep<E: Target>(ctx: &mut Context<E>) {
    ctx.isecs.par_iter_mut().for_each(|isec| {
        if !isec.take_visited() {
            isec.kill();
        }
    });

    crate::input_files::remove_dead_unwind_info(ctx);
    for rec in &ctx.unwind_records {
        if let Some(id) = rec.personality() {
            ctx.symbols[id].mark_used();
        }
    }
    for fde in &ctx.fdes {
        if let Some(id) = ctx.cies[fde.cie as usize].personality {
            ctx.symbols[id].mark_used();
        }
    }
    crate::objc::drop_dead_objc_stubs(ctx);
    if let Some(id) = ctx.objc_stubs.msgsend_sym {
        ctx.symbols[id].mark_used();
    }
    for &func in &ctx.init_offsets.init_funcs {
        if let InitFunc::Imported(id) = func {
            ctx.symbols[id].mark_used();
        }
    }
    for id in initial_undefines(ctx) {
        ctx.symbols[id].mark_used();
    }
}

/// -why_live prints, on stderr, for each live symbol whose name matches
/// a -why_live pattern ("*" wildcards), what keeps it alive: the symbol
/// and its file, then the subsection whose reference made its subsection
/// live, and that one's, each a step further indented, up to a root and
/// why it is one. For an import or absolute symbol that isn't itself
/// a root, start with the first live subsection that refers to it.
fn print_why_live<E: Target>(ctx: &Context<E>, redirects: &[usize], why: &[Why]) {
    let matches = |sym: &Symbol| ctx.args.why_live.find(sym.name()) != -1;
    let print_chain = |mut step: Why| {
        for depth in 1.. {
            let indent = depth * 2;
            match step {
                Why::From(id) => {
                    let isec = &ctx.isecs[id as usize];
                    let name = isec.name(ctx);
                    let file = ctx.objs[isec.file as usize].mf.name.display();
                    notice!("{:indent$}{} from {file}", "", display(&name));
                    step = why[id as usize];
                }
                Why::Root(root) => {
                    notice!("{:indent$}{}", "", root.name());
                    return;
                }
                Why::Dead => return,
            }
        }
    };

    let initial: HashSet<_> = initial_undefines(ctx).collect();
    let mut seen = HashSet::new();
    for (i, obj) in ctx.objs.iter().enumerate().filter(|(_, obj)| obj.is_reachable) {
        for &id in &obj.symbols {
            let sym = &ctx.symbols[id];
            if sym.file() != Some(FileId::Obj(i as u32)) || !matches(sym) {
                continue;
            }
            let reason = if let Some(isec) = sym.input_section() {
                let isec = redirects[isec as usize];
                if !ctx.isecs[isec].is_alive() {
                    continue;
                }
                why[isec]
            } else if !sym.is_absolute(ctx) {
                continue;
            } else if is_symbol_root(ctx, sym) {
                Why::Root(if sym.no_dead_strip() { Root::Kept } else { Root::Export })
            } else if initial.contains(&id) {
                Why::Root(Root::Undefined)
            } else {
                continue;
            };
            if seen.insert(id) {
                notice!("{} from {}", display(sym.name()), obj.mf.name.display());
                print_chain(reason);
            }
        }
    }

    for (id, isec) in ctx.isecs.iter().enumerate().filter(|(_, isec)| isec.is_emitted()) {
        let file = &ctx.objs[isec.file as usize];
        for rel in isec.rels(file) {
            let Some(sym_id) = rel.sym(file) else { continue };
            let sym = &ctx.symbols[sym_id];
            let path = match sym.file() {
                Some(FileId::Dylib(i)) if i != u32::MAX => &ctx.dylibs[i as usize].path,
                Some(FileId::Obj(i)) if sym.is_absolute(ctx) => &ctx.objs[i as usize].mf.name,
                _ => continue,
            };
            if matches(sym) && seen.insert(sym_id) {
                notice!("{} from {}", display(sym.name()), path.display());
                print_chain(Why::From(id as u32));
            }
        }
    }
}
