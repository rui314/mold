//! Symbol resolution and archive member selection.
//!
//! Name interning and selection of the prevailing definition are separate
//! passes. First, all files (even archive members) are eligible. The
//! selected definitions give us edges for a parallel reachability walk.
//! Only reachable files can add default libraries or other options via
//! .drectve. Finally we resolve again, excluding unextracted files and
//! discarded COMDATs.

use std::cmp::Reverse;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

use hashbrown::{HashMap, HashSet};
use mold_common::bytes::display;
use mold_common::perf::Counter;
use mold_common::{error, fatal, notice};
use rayon::prelude::*;

use crate::arch::Target;
use crate::cmdline::{self, Args, Directives};
use crate::coff::*;
use crate::context::Context;
use crate::input_files::{FileId, FileKind, InputFile, par_objects_mut};
use crate::input_sections::{Comdat, SectionId};
use crate::lto::Lto;
use crate::reader::Reader;
use crate::symbol::{Definition, Kind, MangledNames, Origin, Symbol, SymbolId};

/// Lower is better. The first library supplying the name wins, even
/// for a COMMON or weak alias (e.g. OLDNAMES.lib). Compare strength
/// and COMMON sizes only between definitions already in the link.
fn rank<E: Target>(files: &[InputFile], def: Definition) -> (u8, u32) {
    let file = &files[def.file.index()];
    // Prefer every compatible definition. Keep the others as a last
    // resort so we can name the offending object if it is needed.
    if !file.is_compatible::<E>() {
        return (4, 0);
    }
    if !file.alive && !file.replaced {
        return (3, 0);
    }
    match def.kind(files) {
        // An optimized definition wins over its own bitcode input.
        // A late weak alias must still refer to an internalized strong
        // definition, so that LTO can emit it on the next pass.
        Kind::Bitcode if file.replaced => (0, 1),
        Kind::ComdatBitcode { .. } | Kind::WeakBitcode if file.replaced => (1, 1),
        Kind::ComdatBitcode { .. }
        | Kind::WeakBitcode
        | Kind::Weak(_, IMAGE_WEAK_EXTERN_SEARCH_ALIAS) => (1, 0),
        // A retired tentative definition is only a placeholder for
        // late references. Prefer the actual COMMON emitted by LLVM
        // or its users in other generated objects will force a retry.
        Kind::Common(_) if file.replaced => (2, u32::MAX),
        Kind::Common(size) => (2, !size),
        _ => (0, 0),
    }
}

fn origin(files: &[InputFile], def: Definition, scope: Scope<'_>) -> Origin {
    match def.kind(files) {
        Kind::Defined(raw, value) => {
            let index = files[def.file.index()].section_map.get(raw).unwrap();
            Origin::Section(SectionId { file: def.file, index }, value)
        }
        Kind::Absolute(value) => Origin::Absolute(value),
        Kind::Common(_) => Origin::Common,
        Kind::Import(thunk) => Origin::Import(def.file, thunk),
        Kind::Bitcode | Kind::ComdatBitcode { .. } | Kind::WeakBitcode => Origin::Bitcode,
        Kind::Weak(index, search) => {
            let file = &files[def.file.index()];
            let id = file.symbols[index as usize];
            if id.is_global() {
                Origin::Alias(id)
            } else if id == SymbolId::LOCAL {
                file.local_origin(def.file, index)
            } else if search != IMAGE_WEAK_EXTERN_SEARCH_ALIAS && scope == Scope::Live {
                fatal!("{}: weak external refers to an auxiliary record", file.input);
            } else {
                // A public alias may still lose to a stronger definition.
                // Check its target once we know which definition won.
                Origin::Undefined
            }
        }
        _ => unreachable!(),
    }
}

fn comdat_selection(groups: &[Vec<Comdat>], id: SectionId) -> u8 {
    let Comdat::Leader(selection, _) = groups[id.file.index()][id.index as usize] else {
        unreachable!()
    };
    selection
}

fn prefer_comdat(
    files: &[InputFile],
    groups: &[Vec<Comdat>],
    old: SectionId,
    new: SectionId,
) -> bool {
    let rank = |id: SectionId| {
        let file = &files[id.file.index()];
        let selection = comdat_selection(groups, id);
        let value = match selection {
            IMAGE_COMDAT_SELECT_LARGEST => {
                file.object().unwrap().sections[id.index as usize].size.get()
            }
            IMAGE_COMDAT_SELECT_NEWEST => file.object().unwrap().timestamp,
            _ => 0,
        };

        // MSVC uses LARGEST (6) for vftables with RTTI and ANY (2)
        // without it. Prefer LARGEST, and give incompatible selections
        // a deterministic winner for the diagnostics below. Break ties
        // in input order, with standalone objects before archive members.
        (selection, value, Reverse((file.input.archive.is_some(), id)))
    };
    rank(new) > rank(old)
}

fn check_comdat(
    files: &[InputFile],
    groups: &[Vec<Comdat>],
    sym: &Symbol,
    new: SectionId,
) -> Option<String> {
    let Origin::Comdat(old) = sym.origin else { unreachable!() };
    if old == new {
        return None;
    }
    let winner = comdat_selection(groups, old);
    let selection = comdat_selection(groups, new);
    if (selection, winner) == (IMAGE_COMDAT_SELECT_ANY, IMAGE_COMDAT_SELECT_LARGEST) {
        return None;
    }
    let a = &files[old.file.index()];
    let b = &files[new.file.index()];
    if selection != winner {
        let (a, b) = if old < new { (a, b) } else { (b, a) };
        return Some(format!(
            "{}: conflicting COMDAT selection for {} in {}",
            a.input, sym, b.input
        ));
    }
    if !matches!(selection, IMAGE_COMDAT_SELECT_SAME_SIZE | IMAGE_COMDAT_SELECT_EXACT_MATCH) {
        return None;
    }
    let a_obj = a.object().unwrap();
    let b_obj = b.object().unwrap();
    let s = &a_obj.sections[old.index as usize];
    let t = &b_obj.sections[new.index as usize];
    if selection == IMAGE_COMDAT_SELECT_SAME_SIZE {
        if s.size == t.size {
            return None;
        }
        let name = a_obj.section_name(s).unwrap_or_else(|e| fatal!("{}: {e}", a.input));
        return Some(format!(
            "{}: COMDAT {} has different sizes in {} and {}",
            sym,
            display(name),
            a.input,
            b.input
        ));
    }
    let lhs = a_obj.section_data(s).unwrap_or_else(|e| fatal!("{}: {e}", a.input));
    let rhs = b_obj.section_data(t).unwrap_or_else(|e| fatal!("{}: {e}", b.input));
    (s.size != t.size || lhs != rhs)
        .then(|| format!("COMDAT {} has different contents in {} and {}", sym, a.input, b.input))
}

#[derive(Clone, Copy, PartialEq)]
enum Scope<'a> {
    All,
    Changed(&'a [bool]),
    Live,
}

fn select_definitions<E: Target>(ctx: &mut Context<E>, scope: Scope<'_>) {
    let (name, changed) = match scope {
        Scope::Changed(mask) => ("update_definitions", Some(mask)),
        _ => ("resolve_symbols_pass", None),
    };
    let _t = ctx.timer(name);
    // A new definition always overrides a synthetic symbol, and an
    // /alternatename retains its original target ID. Only local imports
    // can lose their fallback when a directive changes another symbol.
    if changed.is_some() {
        for &(id, _) in &ctx.local_imports {
            ctx.symbols[id].origin = Origin::Undefined;
        }
    }

    let files = &ctx.files;
    let editor = ctx.symbols.editor();
    files.par_iter().enumerate().for_each(|(i, file)| {
        if changed.is_some_and(|mask| !mask[i]) || scope == Scope::Live && !file.alive {
            return;
        }
        // A late reference to a bitcode definition can require another
        // round of LTO. Ignore superseded outputs.
        if file.replaced && !file.is_lto_input() {
            return;
        }
        for (j, (id, kind)) in file.global_symbols().enumerate() {
            if !kind.is_definition()
                && !matches!(kind, Kind::Weak(_, IMAGE_WEAK_EXTERN_SEARCH_ALIAS))
            {
                continue;
            }
            if scope == Scope::Live
                && let Kind::Defined(index, _) = kind
                && file.section_map.get(index).is_none()
            {
                continue;
            }
            let def = Definition { file: FileId(i as u32), index: j as u32 };
            editor.with_symbol(id, |sym| {
                if let Some(old) = sym.owner() {
                    if old == def {
                        return;
                    }
                    // Resolve ties in input order, independent of thread
                    // scheduling and of the order of archive extraction.
                    if (rank::<E>(files, def), def) >= (rank::<E>(files, old), old) {
                        return;
                    }
                }
                sym.set_owner(def);
                sym.origin = origin(files, def, scope);
            });
        }
    });

    // Guard table addresses, counts and flags aren't known until after
    // layout. Giving them all the same value here would cause ICF to
    // consider relocations against different symbols identical.
    let tables = ctx.syms.guard.into_iter().flatten();
    for id in tables.chain([ctx.syms.guard_flags]) {
        let sym = &mut ctx.symbols[id];
        if let Some(def) = sym.owner() {
            // An explicit zero is also a placeholder. Only diagnose
            // conflicts with definitions selected for the final link.
            if scope != Scope::Live {
                continue;
            }
            if def.kind(files) != Kind::Absolute(0) {
                error!(
                    "duplicate symbol: {}\n>>> defined in {}\n>>> defined by the linker",
                    sym,
                    files[def.file.index()].input
                );
            }
        }
        sym.origin = Origin::Guard;
    }
    if ctx.symbols[ctx.syms.enclave_config].owner().is_none() {
        ctx.symbols[ctx.syms.enclave_config].origin = Origin::Absolute(0);
    }
    if ctx.symbols[ctx.syms.image_base].owner().is_none() {
        ctx.symbols[ctx.syms.image_base].origin = Origin::ImageBase;
    }

    // Bind the weak references used by aliases before /entry, /export
    // or LTO inspects them. A definition in a newly selected member
    // supersedes a private fallback. A prior /alternatename does not.
    ctx.symbols.bind_weak_references(|id, sym, def| {
        if scope == Scope::Live && !files[def.file.index()].alive {
            return Origin::Undefined;
        }
        let available = match sym.owner() {
            Some(owner) => {
                let file = &files[owner.file.index()];
                file.alive
                    || file.replaced
                    || matches!(def.kind(files), Kind::Weak(_, IMAGE_WEAK_EXTERN_SEARCH_LIBRARY))
            }
            None => !matches!(sym.origin, Origin::Alias(_)),
        };
        if available && sym.origin != Origin::Undefined {
            Origin::Alias(id)
        } else {
            origin(files, def, scope)
        }
    });
}

fn resolve_fallbacks<E: Target>(ctx: &mut Context<E>, state: &mut Resolution) {
    let _t = ctx.timer("resolve_fallbacks");
    for &(from, to) in &state.alternates {
        if ctx.symbols[from].origin == Origin::Undefined {
            ctx.symbols[from].origin = Origin::Alias(to);
        }
    }

    // A dllexported function can also be declared dllimport by another
    // TU in the same image. Give __imp_F a local pointer to F.
    state.imports.extend(ctx.symbols.take_imports().map(|id| (id, None)));
    let local: Vec<_> = state
        .imports
        .par_iter_mut()
        .filter_map(|(id, target)| {
            let id = *id;
            let sym = &ctx.symbols[id];
            // For /alternatename:__imp_f=__imp_g an actual definition of
            // __imp_g wins. Otherwise prefer a local pointer to f, even
            // if g is also defined locally. Check all aliases before
            // installing any local pointers so the order cannot matter.
            if sym.owner().is_some()
                || ctx.symbols[ctx.try_canonical(id)?].origin != Origin::Undefined
            {
                return None;
            }
            // A later default library can supply a missing F. Its ID
            // stays valid even when a different definition wins.
            if target.is_none() {
                *target = ctx.symbols.lookup(&sym.name[b"__imp_".len()..]);
            }
            let other = (*target)?;
            // Clang emits a weak definition of f as an alias for
            // .weak.f.default. Check the target, ignoring cycles in
            // unused archive members. Keep the reference to f so we
            // extract the member defining the alias as well.
            let target = ctx.try_canonical(other)?;
            match ctx.symbols[target].origin {
                // An alias of an imported function needs a pointer to
                // its thunk when no import record defines __imp_f.
                Origin::Section(..)
                | Origin::Common
                | Origin::Bitcode
                | Origin::Import(_, true) => Some((id, other)),
                _ => None,
            }
        })
        .collect();
    for &(id, target) in &local {
        ctx.symbols[id].origin = Origin::LocalImport(target);
    }
    ctx.local_imports = local;
}

// Report conflicts against the final winner in input order, independent
// of the order in which workers presented the definitions. Include short
// imports, as extracting __imp_f can also introduce a definition of f.
fn check_duplicate_symbols<E: Target>(ctx: &Context<E>) {
    let _t = ctx.timer("check_duplicate_symbols");
    let conflicts: Vec<_> = ctx
        .files
        .par_iter()
        .enumerate()
        .filter(|(_, file)| file.alive)
        .flat_map_iter(|(i, file)| {
            file.global_symbols().enumerate().filter_map(move |(j, (id, kind))| {
                let def = Definition { file: FileId(i as u32), index: j as u32 };
                let sym = &ctx.symbols[id];
                match kind {
                    Kind::Weak(index, IMAGE_WEAK_EXTERN_SEARCH_ALIAS) => {
                        return (file.symbols[index as usize] == SymbolId::AUX
                            && sym.owner() == Some(def))
                        .then_some((id, def));
                    }
                    Kind::Defined(index, _) if file.section_map.get(index).is_none() => {
                        return None;
                    }
                    Kind::Common(_) | Kind::Weak(..) | Kind::Undefined | Kind::Optional => {
                        return None;
                    }
                    _ => (),
                }
                let owner = sym.owner()?;
                if owner == def {
                    return None;
                }
                let other = owner.kind(&ctx.files);
                if matches!(other, Kind::Weak(..) | Kind::Common(_))
                    || matches!(kind, Kind::Absolute(_)) && kind == other
                {
                    return None;
                }
                Some((id, def))
            })
        })
        .collect();

    for (id, def) in conflicts {
        let file = &ctx.files[def.file.index()];
        if matches!(def.kind(&ctx.files), Kind::Weak(..)) {
            fatal!("{}: weak external refers to an auxiliary record", file.input);
        }
        let sym = &ctx.symbols[id];
        sym.report_duplicate(&ctx.files[sym.owner().unwrap().file.index()], file);
    }
}

fn eliminate_comdats<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("eliminate_comdats");
    let files = &ctx.files;
    // Archive extraction and LTO have finished. Keep the original file
    // IDs for symbol lookups, but only divide the selected objects among
    // workers. A long tail of import members can dwarf that list.
    ctx.object_ids = files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.alive && f.object().is_some())
        .map(|(i, _)| FileId(i as u32))
        .collect();

    let mut groups = vec![Vec::new(); files.len()];
    par_objects_mut(&ctx.object_ids, &mut groups).for_each(|(id, groups)| {
        let file = &files[id.index()];
        *groups = file.read_comdats().unwrap_or_else(|e| fatal!("{}: {e}", file.input));
    });

    // Only COMDAT leaders compete here. If an ordinary definition
    // of the same name appeared first, using it to discard the COMDAT
    // would hide a duplicate symbol from the final resolution pass.
    let leaders = || {
        ctx.object_ids.par_iter().flat_map_iter(|&file| {
            groups[file.index()].iter().enumerate().filter_map(move |(i, group)| {
                let Comdat::Leader(_, key) = *group else { return None };
                key.is_global().then(|| (SectionId::new(file, i), key))
            })
        })
    };
    let editor = ctx.symbols.editor();
    leaders().for_each(|(new, key)| {
        editor.with_symbol(key, |sym| {
            if let Origin::Comdat(old) = sym.origin
                && !prefer_comdat(files, &groups, old, new)
            {
                return;
            }
            sym.origin = Origin::Comdat(new);
        });
    });

    // Compare against the winner. An intermediate choice can depend
    // on which worker acquired the symbol lock first.
    let t = ctx.timer("check_comdats");
    let errors: Vec<_> = leaders()
        .filter_map(|(id, key)| check_comdat(files, &groups, &ctx.symbols[key], id))
        .collect();
    for msg in errors {
        error!("{msg}");
    }
    drop(t);

    // During selection the IDs above refer to the original object file.
    // The final symbol resolution pass will assign new IDs after compaction.
    let _t = ctx.timer("parse_input_sections");
    par_objects_mut(&ctx.object_ids, &mut ctx.files).for_each(|(id, file)| {
        let winner =
            |index, key| ctx.symbols[key].origin == Origin::Comdat(SectionId::new(id, index));
        file.init_sections(&ctx.args, &groups[id.index()], winner)
            .unwrap_or_else(|e| fatal!("{}: {e}", file.input));
    });

    // Record where each discarded COMDAT section went, so that
    // relocations against a section symbol in a discarded copy
    // (GCC jump tables in .rdata reference .text$ functions this
    // way) resolve to the kept copy. Symbol origins still name
    // the winning leader by its pre-compaction section here.
    let mut winners: HashMap<(FileId, u32), SectionId> = HashMap::new();
    for &file_id in &ctx.object_ids {
        let groups = &groups[file_id.index()];
        let Some(obj) = ctx.files[file_id.index()].object() else { continue };
        for i in 0..groups.len() {
            let mut leader = i;
            let mut steps = 0;
            while let Comdat::Associative(parent) = groups[leader] {
                leader = parent as usize;
                steps += 1;
                if steps > groups.len() {
                    break;
                }
            }
            let Comdat::Leader(_, key) = groups[leader] else { continue };
            if !key.is_global() {
                continue;
            }
            let Origin::Comdat(winner) = ctx.symbols[key].origin else { continue };
            if winner.file == file_id && winner.index == leader as u32 {
                continue;
            }
            let winner_orig = if i == leader {
                winner.index
            } else {
                let name = obj.section_name(&obj.sections[i]).unwrap_or(&[]);
                let Some(wfile) = ctx.files[winner.file.index()].object() else { continue };
                let Some(wj) = wfile
                    .sections
                    .iter()
                    .position(|s| wfile.section_name(s).unwrap_or(&[]) == name)
                else {
                    continue;
                };
                wj as u32
            };
            let Some(dense) = ctx.files[winner.file.index()].section_map.get(winner_orig) else {
                continue;
            };
            winners.insert((file_id, i as u32), SectionId { file: winner.file, index: dense });
        }
    }
    ctx.comdat_winners = winners;
}

fn add_directives(args: &mut Args, d: Directives) {
    let dest = &mut args.directives;
    dest.default_libs.extend(d.default_libs);
    dest.no_default_libs |= d.no_default_libs;
    dest.excluded_libs.extend(d.excluded_libs);
    dest.includes.extend(d.includes);
    dest.alternate_names.extend(d.alternate_names);
    dest.fail_if_mismatch.extend(d.fail_if_mismatch);
    dest.exports.extend(d.exports);
    // Many objects can contain the same directive. Keep the first
    // /merge and the last /section for each name, as on the command line.
    for (src, dest_name) in d.merges {
        dest.merges.entry(src).or_insert(dest_name);
    }
    dest.section_flags.extend(d.section_flags);
    dest.manifest_dependencies.extend(d.manifest_dependencies);
    args.entry = args.entry.take().or(d.entry);
    args.subsystem = d.subsystem.unwrap_or(args.subsystem);
    args.subsystem_version = d.subsystem_version.or(args.subsystem_version);
    if let Some(stack) = d.stack {
        args.stack = stack;
    }
    args.checksum |= d.checksum;
}

fn process_directives<E: Target>(ctx: &mut Context<E>, first: usize) {
    let _t = ctx.timer("parse_directives");
    // Most archive members have no directives to process. Gather the
    // files that do before Rayon divides the work, or a few workers
    // can end up parsing most of the directives.
    let files: Vec<_> =
        ctx.files[first..].par_iter_mut().filter(|f| f.alive && !f.directives.is_empty()).collect();

    // Drop repeated /EXPORT directives within each job. The first
    // occurrence in input order survives regardless of job boundaries.
    let directives: Vec<_> = files
        .into_par_iter()
        .with_min_len(256)
        .map_init(HashSet::new, |seen, f| {
            let data = std::mem::take(&mut f.directives);
            cmdline::parse_directives(data, f.input, seen)
        })
        .collect();
    // Emit diagnostics in input order, just as we apply the directives.
    for result in directives {
        let (d, errors) = result.unwrap_or_else(|err| fatal!("{err}"));
        for err in errors {
            error!("{err}");
        }
        add_directives(&mut ctx.args, d);
    }
}

/// An explicit /entry overrides the CRT startup routine, but the main
/// function still determines the subsystem when /subsystem is absent.
fn startup<E: Target>(ctx: &Context<E>, state: &mut Resolution) -> (SymbolId, u16, bool) {
    let names = &ctx.syms.startup;
    let choices = match ctx.args.subsystem {
        _ if ctx.args.dll || (state.entry.is_some() && ctx.args.subsystem.is_some()) => &[][..],
        Some(IMAGE_SUBSYSTEM_WINDOWS_GUI) => &names[2..],
        Some(_) => &names[..2],
        None => &names[..],
    };

    // A user-supplied /alternatename alone does not declare a main
    // function. A weak external counts if its fallback is defined.
    let defined = |id| ctx.symbols[id].owner().is_some() && ctx.is_defined(id);
    let found = choices.iter().find(|&&(id, _)| defined(id));
    let entry = state.entry.or(ctx.args.dll.then_some(ctx.syms.dll_startup));
    let known = entry.or_else(|| found.map(|&(_, id)| id));

    // Batch all C++ requests, including possible startup routines if
    // we still need to infer one from a C++ main function.
    let candidates = if found.is_none() { choices } else { &[] };
    let wanted = state
        .undecorated
        .iter()
        .map(|&(_, id)| id)
        .chain(known.filter(|_| !ctx.args.no_entry))
        .chain(candidates.iter().flat_map(|&(id, crt)| [id, crt]))
        .filter(|&id| !ctx.is_defined(id));
    state.cpp.find(&ctx.symbols, wanted);

    // Also recognize a global C++ function, but not a method named main.
    let found = found.or_else(|| {
        choices.iter().find(|&&(id, _)| {
            let name = ctx.symbols[id].name;
            state.cpp.get(name).iter().any(|&id| {
                ctx.symbols[id].name[name.len() + 1..].starts_with(b"@@Y") && defined(id)
            })
        })
    });
    let startup = found.or_else(|| choices.first()).map(|&(_, id)| id);
    let gui = ctx.args.dll || startup == Some(names[2].1) || startup == Some(names[3].1);
    let default = if gui { IMAGE_SUBSYSTEM_WINDOWS_GUI } else { IMAGE_SUBSYSTEM_WINDOWS_CUI };
    // Without a plain main, a later library may change the CRT choice.
    (entry.or(startup).unwrap(), ctx.args.subsystem.unwrap_or(default), known.is_none())
}

/// Archive extraction and LTO can add directives or change the
/// prevailing definitions. Intern only the newly added names. An ID
/// always refers to the current definition of the same name.
#[derive(Default)]
struct Resolution {
    entry: Option<SymbolId>,
    includes: Vec<SymbolId>,
    alternates: Vec<(SymbolId, SymbolId)>,
    exports: Vec<Option<SymbolId>>,
    explicit_exports: usize,
    undecorated: Vec<(usize, SymbolId)>,
    cpp: MangledNames,
    imports: Vec<(SymbolId, Option<SymbolId>)>,
}

impl Resolution {
    fn update<E: Target>(&mut self, ctx: &mut Context<E>) {
        if self.entry.is_none()
            && let Some(entry) = &ctx.args.entry
        {
            self.entry = Some(ctx.symbols.intern(entry.as_bytes()));
        }
        let args = &mut ctx.args.directives;
        for name in args.includes.drain(..) {
            self.includes.push(ctx.symbols.intern(name.as_bytes()));
        }
        // An alias can appear only in /entry or /include. Intern both
        // ends before choosing definitions so chains work in either order.
        for (from, to) in args.alternate_names.drain(..) {
            let from = ctx.symbols.intern(from.as_bytes());
            let to = ctx.symbols.intern(to.as_bytes());
            self.alternates.push((from, to));
        }

        // A large C++ DLL can have hundreds of thousands of exports.
        // Look them up in parallel, then insert only the missing names.
        let first = self.exports.len();
        let added = &args.exports[first..];
        self.exports.par_extend(added.par_iter().map(|e| {
            if e.forward_to.is_some() { None } else { ctx.symbols.lookup(e.target.as_bytes()) }
        }));
        for (e, id) in added.iter().zip(&mut self.exports[first..]) {
            if id.is_none() && e.forward_to.is_none() {
                *id = Some(ctx.symbols.intern(e.target.as_bytes()));
            }
        }
    }
}

fn find_roots<E: Target>(
    ctx: &mut Context<E>,
    state: &mut Resolution,
) -> (Result<u16, String>, usize) {
    let _t = ctx.timer("find_roots");
    ctx.roots.clear();
    // Only /export and .def accept undecorated C++ names. A compiler's
    // .drectve already gives the exact spelling of the symbol.
    let count = std::mem::take(&mut state.explicit_exports);
    for (i, &id) in state.exports[..count].iter().enumerate() {
        if let Some(id) = id
            && (!ctx.is_defined(id) || matches!(ctx.symbols[id].origin, Origin::Alias(_)))
        {
            state.undecorated.push((i, id));
        }
    }
    let (entry, subsystem, provisional) = startup(ctx, state);
    // Other roots can pull in a library with an exact definition.
    // Defer an ambiguous C++ match until archive extraction is complete.
    let mut result = Ok(subsystem);
    let mut fallbacks = Vec::new();
    let mut resolve = |plain, index: Option<usize>| match ctx.resolve_undecorated(&state.cpp, plain)
    {
        Ok(id) if id != plain || (index.is_none() && provisional) => {
            fallbacks.push((index, id));
            None
        }
        Ok(id) => Some(id),
        Err(err) => {
            if result.is_ok() {
                result = Err(err);
            }
            None
        }
    };
    let entry = if ctx.args.no_entry { None } else { resolve(entry, None) };
    for &(i, id) in &state.undecorated {
        state.exports[i] = resolve(id, Some(i));
    }
    ctx.entry = entry;
    ctx.roots.extend(entry);
    ctx.roots.extend_from_slice(&state.includes);
    ctx.roots.extend(state.exports.iter().flatten().copied());

    for id in [ctx.syms.tls_used, ctx.syms.load_config] {
        if let Some(def) = ctx.symbols[id].owner()
            && ctx.files[def.file.index()].is_compatible::<E>()
            && (ctx.files[def.file.index()].alive || id == ctx.syms.load_config)
        {
            ctx.roots.push(id);
        }
    }
    if ctx.delay_helper.is_none()
        && !ctx.args.delay_loads.is_empty()
        && ctx.files.iter().any(|file| file.alive && file.is_delayed(&ctx.args))
    {
        ctx.delay_helper = Some(ctx.symbols.intern(b"__delayLoadHelper2"));
    }
    // Visit provisional roots at the same priority as /alternatename.
    let direct = ctx.roots.len();
    for (index, id) in fallbacks {
        if let Some(i) = index {
            state.exports[i] = Some(id);
        } else {
            ctx.entry = Some(id);
        }
        ctx.roots.push(id);
    }
    (result, direct)
}

fn references(file: &InputFile) -> impl Iterator<Item = SymbolId> + '_ {
    file.global_symbols().filter_map(|(id, kind)| match kind {
        Kind::Undefined | Kind::Weak(_, IMAGE_WEAK_EXTERN_SEARCH_LIBRARY) => Some(id),
        _ => None,
    })
}

// A /defaultlib from a selected member may define the original name
// of an /alternatename or a locally resolved dllimport. Extract those
// fallbacks only after ordinary references, and short imports last.
const IMPORT: u8 = 1;
const FALLBACK: u8 = 2;
const DIRECT: u8 = 3;

// As in ELF, the first worker to reach a member by a direct reference
// schedules its edges immediately.
// If we end up extracting a fallback, follow its edges in the next walk.
fn visit_symbol<'s, E: Target>(
    ctx: &'s Context<E>,
    scope: &rayon::Scope<'s>,
    marked: &'s [AtomicU8],
    id: SymbolId,
    priority: u8,
) {
    // SEARCH_LIBRARY looks for a real definition of the public name.
    // Its private fallback takes precedence over an /alternatename or
    // local import, so neither should pull in an archive member.
    let (target, priority) = if let Some(name) = ctx.symbols[id].weak_target() {
        (name, priority)
    } else {
        // Stop at the first real owner. The target of an object alias
        // is another symbol in that object. Its search type determines
        // whether references() will request it from an archive.
        // A later library can break a cycle. Diagnose it only if a
        // live reference still reaches it after symbol resolution.
        let Some(target) = ctx.follow_aliases(id, |sym| match sym.origin {
            Origin::Alias(t) | Origin::LocalImport(t) if sym.owner().is_none() => Some(t),
            _ => None,
        }) else {
            return;
        };
        (target, if target == id { priority } else { FALLBACK })
    };
    let Some(def) = ctx.symbols[target].owner() else { return };
    let i = def.file.index();
    let file = &ctx.files[i];
    if file.alive || file.replaced {
        return;
    }

    // Concurrent direct references must win over fallbacks.
    let mark = if file.is_import_member() { IMPORT } else { priority };
    if marked[i].load(Relaxed) < mark && marked[i].fetch_max(mark, Relaxed) < mark && mark == DIRECT
    {
        scope.spawn(move |scope| {
            for id in references(file) {
                visit_symbol(ctx, scope, marked, id, DIRECT);
            }
        });
    }
}

fn mark_live_objects<E: Target>(
    ctx: &mut Context<E>,
    changed: Option<&[bool]>,
    refs: &mut Vec<SymbolId>,
    direct: usize,
) -> Option<Vec<bool>> {
    let _t = ctx.timer("mark_live_objects");

    // A reference to a section in a live file cannot pull in another
    // member until LTO replaces the file. Save the original IDs of the
    // remaining references so we can follow them after /defaultlib or
    // /alternatename introduces a new target.
    refs.par_extend(
        ctx.files
            .par_iter()
            .enumerate()
            .filter(|(i, f)| changed.is_none_or(|mask| mask[*i]) && f.alive)
            .flat_map_iter(|(_, f)| references(f))
            .filter(|&id| match ctx.symbols[id].origin {
                Origin::Section(sec, _) if ctx.symbols[id].owner().is_some() => {
                    !ctx.files[sec.file.index()].alive
                }
                _ => true,
            }),
    );

    let mut marked: Vec<_> = (0..ctx.files.len()).map(|_| AtomicU8::new(0)).collect();
    rayon::scope(|scope| {
        let (roots, fallbacks) = ctx.roots.split_at(direct);
        roots
            .par_iter()
            .chain(ctx.delay_helper.par_iter())
            .chain(refs.par_iter())
            .map(|&id| (id, DIRECT))
            .chain(fallbacks.par_iter().map(|&id| (id, FALLBACK)))
            .for_each(|(id, priority)| visit_symbol(ctx, scope, &marked, id, priority));
    });

    // Commit one priority at a time. Only selected members can
    // contribute directives, dependencies or a new winning definition.
    let priority = marked.iter_mut().map(|m| *m.get_mut()).max().unwrap_or(0);
    if priority == 0 {
        return None;
    }
    let mut selected = vec![false; ctx.files.len()];
    for (i, flag) in marked.into_iter().enumerate() {
        if flag.into_inner() != priority {
            continue;
        }
        let file = &mut ctx.files[i];
        file.check_machine::<E>().unwrap_or_else(|e| fatal!("{}: {e}", file.input));
        file.alive = true;
        selected[i] = true;
        if ctx.args.verbose && !file.is_import_member() {
            notice!("Loaded {}", file.input);
        }
    }
    Some(selected)
}

/// Loading a default library or extracting a member may add directives.
/// Keep following them until all archive references are resolved.
fn resolve_archives<E: Target>(
    ctx: &mut Context<E>,
    reader: &mut Reader,
    state: &mut Resolution,
) -> u16 {
    let mut selected: Option<Vec<bool>> = None;
    let mut refs = Vec::new();
    loop {
        // /defaultlib can name a standalone object or an archive
        // loaded with /wholearchive. Such files are already live and
        // may request more libraries without extracting any members.
        let mut start = 0;
        loop {
            process_directives(ctx, start);
            start = ctx.files.len();
            if !reader.read_defaults(ctx) {
                break;
            }
        }
        state.update(ctx);
        if let Some(changed) = &mut selected {
            // Loading a member can only improve the rank of its
            // definitions. Only newly selected members and newly added
            // default libraries can supply better definitions.
            changed.resize(ctx.files.len(), true);
            select_definitions(ctx, Scope::Changed(changed));
        } else {
            // First pass or after LTO, which can retire old definitions.
            select_definitions(ctx, Scope::All);
        }
        resolve_fallbacks(ctx, state);
        add_auto_import_aliases(ctx);
        let (subsystem, direct) = find_roots(ctx, state);
        selected = mark_live_objects(ctx, selected.as_deref(), &mut refs, direct);
        if selected.is_none() {
            return subsystem.unwrap_or_else(|err| fatal!("{err}"));
        }
    }
}

pub fn resolve_symbols<E: Target>(ctx: &mut Context<E>, mut reader: Reader) {
    let mut state =
        Resolution { explicit_exports: ctx.args.directives.exports.len(), ..Default::default() };
    let _t = ctx.timer("resolve_symbols");

    // Code generation changes both definitions and references. Repeat
    // archive extraction with the new objects in place of the bitcode.
    let mut lto = Lto::default();
    loop {
        let subsystem = resolve_archives(ctx, &mut reader, &mut state);
        if !lto.run(ctx) {
            // Keep the roots chosen during extraction. A main function
            // in an archive can select a startup routine even when that
            // routine never references the member itself.
            ctx.args.subsystem = Some(subsystem);
            break;
        }
        ctx.symbols.clear_definitions();
    }

    {
        let mut values = HashMap::new();
        for (name, val) in &ctx.args.directives.fail_if_mismatch {
            if let Some(prev) = values.insert(name, val)
                && prev != val
            {
                error!("/failifmismatch: mismatch detected for {name}: {prev} versus {val}");
            }
        }
    }
    ctx.symbols.finish_gather();
    eliminate_comdats(ctx);

    // Resolve the selected definitions using the compacted section IDs.
    ctx.symbols.clear_definitions();
    select_definitions(ctx, Scope::Live);
    check_duplicate_symbols(ctx);
    resolve_fallbacks(ctx, &mut state);

    for (i, plain) in state.undecorated {
        let id = state.exports[i].unwrap();
        if id != plain {
            ctx.args.directives.exports[i].set_mangled(ctx.symbols[id].name);
        }
    }
    for (e, id) in ctx.args.directives.exports.iter_mut().zip(state.exports) {
        e.symbol = id;
    }
    // GNU ld auto-exports by default, but suppresses it when the
    // link has any explicit exports (dllexport, .def, /export).
    // --export-all-symbols forces it on, --exclude-all-symbols off.
    let auto_export = match ctx.args.export_all_symbols {
        Some(forced) => forced,
        None => ctx.args.mingw && ctx.args.directives.exports.is_empty(),
    };
    if auto_export && ctx.args.dll {
        add_auto_exports(ctx);
    }
    add_auto_import_aliases(ctx);
    if ctx.args.verbose {
        notice!(
            "mold: selected {} of {} inputs",
            ctx.files.iter().filter(|f| f.alive).count(),
            ctx.files.len()
        );
    }
    error::checkpoint();
}

/// Object files whose globals are never auto-exported, following
/// GNU ld and LLD: the CRT startup objects define names such as
/// DllMainCRTStartup and __gcc_register_frame that are not part of
/// the DLL's interface.
const EXCLUDED_OBJECTS: &[&[u8]] = &[
    b"crt0.o",
    b"crt1.o",
    b"crt1u.o",
    b"dllcrt1.o",
    b"dllcrt2.o",
    b"gcrt0.o",
    b"gcrt1.o",
    b"crtbegin.o",
    b"crtend.o",
    b"crtbeginT.o",
    b"crtendT.o",
    b"crtbeginS.o",
    b"crtendS.o",
    b"crtbeginD.o",
    b"crtendD.o",
    b"dllmain.o",
];

const EXCLUDED_PREFIXES: &[&[u8]] = &[
    b"__imp_",
    b"__IMPORT_DESCRIPTOR_",
    b"__nm_",
    b"__rtti_",
    b"__profc_",
    b"__profd_",
    b"__pyx_",
    b"___pyx_",
    b"_imp_",
    b".",
];

/// Libraries whose members are never auto-exported, following
/// GNU ld and LLD.
const EXCLUDED_LIBS: &[&str] = &[
    "libgcc",
    "libstdc++",
    "libmingw32",
    "libmingwex",
    "libsupc++",
    "libobjc",
    "libgcj",
    "libclang_rt",
    "libcygwin",
    "libc++",
    "libunwind",
    "libmsvcrt",
    "libucrt",
    "libwinpthread",
    "libgcc_s",
    "libgcc_eh",
    "libgfortran",
    "libquadmath",
    "libatomic",
    "libgomp",
    "libssp",
];

fn excluded_library(archive: &[u8]) -> bool {
    let base = String::from_utf8_lossy(archive)
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    EXCLUDED_LIBS.iter().any(|lib| {
        base.strip_prefix(lib).is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with('.')
                || rest.starts_with('-')
                || rest.as_bytes().first().is_some_and(|c| c.is_ascii_digit())
        })
    })
}

/// --export-all-symbols: export every global defined by an object
/// file, including archive members except those from excluded
/// libraries, the CRT startup objects, and symbol shapes GNU ld
/// excludes. The exports also become GC roots so that
/// --gc-sections keeps them.
fn add_auto_exports<E: Target>(ctx: &mut Context<E>) {
    let mut taken: HashSet<Vec<u8>> =
        ctx.args.directives.exports.iter().map(|e| e.name.as_bytes().to_vec()).collect();
    let excluded: HashSet<Vec<u8>> =
        ctx.args.exclude_symbols.iter().map(|s| s.as_bytes().to_vec()).collect();
    for (index, file) in ctx.files.iter().enumerate() {
        if !file.alive {
            continue;
        }
        if file.input.archive.is_some_and(excluded_library) {
            continue;
        }
        if !matches!(file.kind, FileKind::Object(_)) {
            continue;
        }
        let name = file.input.path().file_name().unwrap_or_default();
        if EXCLUDED_OBJECTS.contains(&name.as_encoded_bytes()) {
            continue;
        }
        for (id, kind) in file.global_symbols() {
            if !kind.is_definition() {
                continue;
            }
            // Only the prevailing definition counts.
            if ctx.symbols[id].owner().is_none_or(|owner| owner.file.index() != index) {
                continue;
            }
            let sym_name = ctx.symbols[id].name;
            if sym_name.is_empty()
                || taken.contains(sym_name)
                || excluded.contains(sym_name)
                || EXCLUDED_PREFIXES.iter().any(|p| sym_name.starts_with(p))
            {
                continue;
            }
            // A __imp_ counterpart marks this as an imported name
            // rather than a definition to export.
            let imp_name = [b"__imp_".as_slice(), sym_name].concat();
            if ctx.symbols.lookup(&imp_name).is_some_and(|imp| ctx.is_defined(imp)) {
                continue;
            }
            let Ok(name) = std::str::from_utf8(sym_name) else { continue };
            let data = match ctx.symbols[id].origin {
                Origin::Section(sec, _) => ctx.section(sec).flags & IMAGE_SCN_CNT_CODE == 0,
                Origin::Common => true,
                _ => false,
            };
            ctx.args.directives.exports.push(crate::cmdline::Export {
                name: name.to_owned(),
                target: name.to_owned(),
                symbol: Some(id),
                data,
                ..Default::default()
            });
            taken.insert(sym_name.to_vec());
            ctx.roots.push(id);
        }
    }
}

/// --enable-auto-import: an undefined data symbol whose `__imp_`
/// counterpart is defined by a data import resolves through that
/// import slot. Relocations against the plain name then contain
/// the slot's address, which a runtime pseudo-relocation (see
/// writer.rs) patches to the imported object's address at startup.
/// This is how MinGW code that was not compiled with
/// __declspec(dllimport) refers to imported variables such as
/// std::cout.
///
/// This runs in every archive-resolution round, before live
/// marking: following the alias is what extracts the import member
/// that defines `__imp_<name>`, since nothing references that name
/// directly.
fn add_auto_import_aliases<E: Target>(ctx: &mut Context<E>) {
    if !ctx.args.mingw || !ctx.args.enable_auto_import {
        return;
    }
    let mut candidates: HashSet<SymbolId> = HashSet::new();
    for file in ctx.files.iter().filter(|f| f.alive) {
        for (id, kind) in file.global_symbols() {
            if kind == Kind::Undefined && !ctx.symbols[id].name.starts_with(b"__imp_") {
                candidates.insert(ctx.canonical(id));
            }
        }
    }
    for id in candidates {
        if ctx.symbols[id].origin != Origin::Undefined {
            continue;
        }
        let imp_name = [b"__imp_".as_slice(), ctx.symbols[id].name].concat();
        let Some(imp) = ctx.symbols.lookup(&imp_name) else { continue };
        let imp = ctx.canonical(imp);
        if matches!(ctx.symbols[imp].origin, Origin::Import(_, false)) {
            ctx.symbols[id].origin = Origin::Alias(imp);
        }
    }
}

pub fn convert_common_symbols<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("convert_common_symbols");
    for &id in &ctx.object_ids {
        ctx.files[id.index()].convert_common_symbols(id, &mut ctx.symbols);
    }
}

/// Count the work done by each pass before the writer releases the
/// per-file symbol tables. In particular, the final image can be much
/// smaller than the set of COMDATs that competed for inclusion.
pub fn show_stats<E: Target>(ctx: &Context<E>) {
    let mut input_bytes = 0;
    let mut input_sections = 0;
    let mut symbol_records = 0;
    let mut globals = 0;
    let mut selected_files = 0;
    let mut selected_sections = 0;
    let mut live_sections = 0;
    let mut relocations = 0;
    for file in &ctx.files {
        input_bytes += file.input.data.len() as i64;
        globals += file.globals.len() as i64;
        if let Some(obj) = file.object() {
            input_sections += obj.sections.len() as i64;
            symbol_records += obj.symbols.len() as i64;
        }
        if file.alive {
            selected_files += 1;
            selected_sections += file.sections.len() as i64;
            for sec in file.sections.iter().filter(|s| s.is_output()) {
                live_sections += 1;
                relocations += sec.relocs(file).len() as i64;
            }
        }
    }
    Counter::print([
        ("total_input_bytes", input_bytes),
        ("input_files", ctx.files.len() as i64),
        ("selected_files", selected_files),
        ("symbol_records", symbol_records),
        ("global_symbols", globals),
        ("input_sections", input_sections),
        ("selected_sections", selected_sections),
        ("live_sections", live_sections),
        ("relocations", relocations),
    ]);
}
