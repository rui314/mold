//! Mark sections reachable from entry points, exports and non-COMDAT
//! sections. In COFF, .pdata and .xdata are often associative COMDATs.
//! Keeping a function must also keep its unwind information, even though
//! there is no relocation pointing from the code to the unwind data.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use mold_common::bytes::display;
use mold_common::{error, notice};
use rayon::prelude::*;

use crate::arch::Target;
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::{InputSection, SectionId};
use crate::symbol::{Origin, SymbolId};

fn input_files<E: Target>(ctx: &Context<E>) -> impl ParallelIterator<Item = (FileId, &InputFile)> {
    ctx.files
        .par_iter()
        .enumerate()
        .filter(|(_, file)| file.alive && !file.sections.is_empty())
        .map(|(i, file)| (FileId(i as u32), file))
}

#[inline]
fn mark_section(sec: &InputSection) -> bool {
    !sec.is_live() && !sec.live.swap(true, Relaxed)
}

// Remember which imports need an IAT entry or a thunk. A reference to a
// locally defined dllimport symbol also keeps the definition itself alive.
fn visit_symbol<E: Target>(
    ctx: &Context<E>,
    mut id: SymbolId,
    missing: &AtomicBool,
) -> Option<SectionId> {
    loop {
        // An alias cycle in a weak external can be reached first by
        // a relocation. Diagnose it in input order with undefined names.
        let Some(target) = ctx.try_canonical(id) else {
            missing.store(true, Relaxed);
            return None;
        };
        let sym = &ctx.symbols[target];
        if sym.referenced.load(Relaxed) {
            return None;
        }
        sym.referenced.store(true, Relaxed);
        match sym.origin {
            Origin::LocalImport(other) => id = other,
            // The delay-load thunk calls the helper. Treat it as a
            // regular edge so a dead import cannot keep the helper alive.
            Origin::Import(file, _) if ctx.files[file.index()].is_delayed(&ctx.args) => {
                id = ctx.delay_helper.unwrap();
            }
            Origin::Section(sec, _) => return Some(sec),
            Origin::Undefined => {
                missing.store(true, Relaxed);
                return None;
            }
            _ => return None,
        }
    }
}

fn collect_root_set<E: Target>(ctx: &Context<E>, missing: &AtomicBool) -> Vec<SectionId> {
    let roots = ctx.roots.par_iter().filter_map(|&id| visit_symbol(ctx, id, missing));
    let sections = input_files(ctx).flat_map_iter(|(id, file)| {
        file.sections.iter().enumerate().filter_map(move |(j, sec)| {
            // Keep the CRT's initializer lists intact. A registration
            // can have no normal references.
            let root = !sec.is_comdat() || !sec.associative && sec.name.starts_with(b".CRT");
            root.then_some(SectionId::new(id, j))
        })
    });
    roots.chain(sections).filter(|&id| mark_section(ctx.section(id))).collect()
}

fn scan_relocations<E: Target>(
    ctx: &Context<E>,
    id: SectionId,
    missing: &AtomicBool,
    mut mark: impl FnMut(SectionId),
) {
    let sec = ctx.section(id);
    if sec.is_metadata() {
        return;
    }
    let file = &ctx.files[id.file.index()];
    for rel in sec.relocs {
        if rel.ty.get() == 0 {
            continue;
        }
        let raw = rel.symbol.get();
        let target = file.symbols[raw as usize];
        if target.is_global() {
            if let Some(s) = visit_symbol(ctx, target, missing) {
                mark(s);
            }
        } else if ctx.args.gc
            && let Origin::Section(s, _) = file.local_origin(id.file, raw)
        {
            mark(s);
        }
    }
}

fn visit_section<E: Target>(
    ctx: &Context<E>,
    id: SectionId,
    depth: usize,
    missing: &AtomicBool,
    next: &mut Vec<SectionId>,
) {
    // Follow a few edges locally before queuing more work. This bounds
    // call stack usage without creating a Rayon task for every edge.
    let mut mark = |target| {
        if mark_section(ctx.section(target)) {
            if depth < 3 {
                visit_section(ctx, target, depth + 1, missing, next);
            } else {
                next.push(target);
            }
        }
    };
    let file = &ctx.files[id.file.index()];
    for child in file.children(ctx.section(id)) {
        mark(SectionId { file: id.file, index: child });
    }
    scan_relocations(ctx, id, missing, mark);
}

const GC_BATCH: usize = 16;

fn visit_batch<'scope, E: Target>(
    ctx: &'scope Context<E>,
    batch: &[SectionId],
    missing: &'scope AtomicBool,
    scope: &rayon::Scope<'scope>,
) {
    let mut next = Vec::new();
    for &id in batch {
        visit_section(ctx, id, 0, missing, &mut next);
        if next.len() >= GC_BATCH {
            let found = std::mem::take(&mut next);
            scope.spawn(move |scope| visit_batch(ctx, &found, missing, scope));
        }
    }
    if !next.is_empty() {
        scope.spawn(move |scope| visit_batch(ctx, &next, missing, scope));
    }
}

fn trace<E: Target>(ctx: &Context<E>) -> bool {
    let missing = AtomicBool::new(false);
    if ctx.args.gc {
        let roots = collect_root_set(ctx, &missing);
        rayon::scope(|scope| {
            roots.par_chunks(GC_BATCH).for_each(|batch| visit_batch(ctx, batch, &missing, scope));
        });
    } else {
        // /OPT:NOREF keeps all sections selected by COMDAT resolution.
        // We still need to find imports and unresolved references.
        ctx.roots.par_iter().for_each(|&id| {
            visit_symbol(ctx, id, &missing);
        });
        input_files(ctx).for_each(|(id, file)| {
            file.sections.par_iter().enumerate().for_each(|(j, sec)| {
                sec.live.store(true, Relaxed);
                scan_relocations(ctx, SectionId::new(id, j), &missing, |_| {});
            });
        });
    }
    missing.into_inner()
}

// A symbol table entry doesn't tell us where the reference came from.
// In particular, an earlier file may use the symbol only in dead code.
// Revisit live relocations in input order to find a deterministic first
// reference. Successful links pay nothing for this second pass.
#[cold]
fn undefined_references<E: Target>(ctx: &Context<E>) -> Vec<(SymbolId, SectionId, u32)> {
    let mut seen = hashbrown::HashSet::new();
    let mut out = Vec::new();
    for (i, file) in ctx.files.iter().enumerate().filter(|(_, file)| file.alive) {
        for (j, sec) in file.sections.iter().enumerate().filter(|(_, s)| s.is_output()) {
            for rel in sec.relocs {
                if rel.ty.get() == 0 {
                    continue;
                }
                let target = file.symbols[rel.symbol.get() as usize];
                if !target.is_global() {
                    continue;
                }
                let id = ctx.canonical(target);
                if ctx.symbols[id].origin == Origin::Undefined && seen.insert(id) {
                    out.push((id, SectionId::new(FileId(i as u32), j), rel.offset.get()));
                }
            }
        }
    }
    out
}

pub fn gc_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("gc_sections");
    if trace(ctx) {
        for (id, sec, offset) in undefined_references(ctx) {
            error!(
                "undefined symbol: {}\n>>> referenced by {}({}+{offset:#x})",
                display(ctx.symbols[id].name),
                ctx.files[sec.file.index()].input,
                display(ctx.section(sec).name)
            );
        }
    }
    error::checkpoint();

    // Even with /OPT:NOREF, a declaration alone doesn't need a slot.
    // Order slots by name so layout is independent of symbol table sharding.
    ctx.local_imports.retain(|&(id, _)| ctx.symbols[id].referenced.load(Relaxed));
    ctx.local_imports.par_sort_unstable_by_key(|&(id, _)| ctx.symbols[id].name);

    if ctx.args.verbose {
        let n = ctx.files.iter().flat_map(|f| &f.sections).filter(|s| s.is_output()).count();
        notice!("mold: {n} live input sections");
    }
}

#[cfg(test)]
mod tests {
    use mold_common::mem::{leak, leak_bytes};

    use super::*;
    use crate::arch::X86_64;
    use crate::coff::*;
    use crate::input_files::Input;

    // Each COMDAT has one relocation to the supplied global symbol.
    fn object(target: SymbolId, names: &[&'static [u8]]) -> InputFile {
        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(names.len() as u16),
            ..Default::default()
        };
        let section =
            SectionHeader { characteristics: U32::new(IMAGE_SCN_LNK_COMDAT), ..Default::default() };
        let mut buf = header.as_bytes().to_vec();
        for _ in names {
            buf.extend_from_slice(section.as_bytes());
        }
        let input = Input { name: b"gc.obj", archive: None, data: leak_bytes(buf) };
        let mut file = InputFile::parse::<X86_64>(input, false).unwrap();
        file.parse_sections().unwrap();
        file.symbols.push(target);
        for (sec, name) in file.sections.iter_mut().zip(names) {
            sec.name = name;
            sec.relocs = leak([Reloc {
                offset: U32::new(7),
                symbol: U32::new(0),
                ty: U16::new(IMAGE_REL_AMD64_REL32),
            }]);
        }
        file
    }

    #[test]
    fn first_live_reference() {
        for gc in [true, false] {
            let mut ctx = Context::<X86_64>::new(Default::default());
            ctx.args.gc = gc;
            let target = ctx.symbols.intern(b"missing");
            let alias = ctx.symbols.intern(b"alias");
            ctx.symbols[alias].origin = Origin::Alias(target);
            ctx.files.push(object(target, &[b".text"]));
            ctx.files.push(object(alias, &[b".text"]));
            ctx.files.push(object(target, &[b".CRT$XCU"]));
            let start = ctx.symbols.intern(b"start");
            ctx.symbols[start].origin = Origin::Section(SectionId::new(FileId(1), 0), 0);
            ctx.roots.push(start);
            assert!(trace(&ctx));
            assert!(ctx.files[2].sections[0].is_live());
            let first = SectionId::new(FileId(u32::from(gc)), 0);
            assert_eq!(undefined_references(&ctx), [(target, first, 7)]);
        }
    }

    #[test]
    fn local_import_and_associations() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        ctx.args.gc = true;
        let target = ctx.symbols.intern(b"target");
        let import = ctx.symbols.intern(b"__imp_target");
        ctx.symbols[import].origin = Origin::LocalImport(target);
        ctx.symbols[target].origin = Origin::Section(SectionId::new(FileId(1), 0), 0);
        ctx.roots.push(import);
        let missing = ctx.symbols.intern(b"missing");
        ctx.files.push(object(missing, &[b".text"]));
        let mut f = object(import, &[b".text", b".pdata", b".debug$S", b".xdata"]);
        f.add_child(0, 2);
        f.add_child(0, 1);
        f.symbols.push(missing);
        f.sections[2].relocs = leak([Reloc { symbol: U32::new(1), ..f.sections[2].relocs[0] }]);
        ctx.files.push(f);
        assert!(!trace(&ctx));
        assert!(!ctx.files[0].sections[0].is_live());
        let sections = &ctx.files[1].sections;
        assert!(sections[0].is_live() && sections[1].is_live() && sections[2].is_live());
        assert!(!sections[3].is_live());
        assert!(ctx.symbols[import].referenced.load(Relaxed));
    }
}
