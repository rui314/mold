//! Mark sections reachable from entry points, exports and non-COMDAT
//! sections. In COFF, .pdata and .xdata are often associative COMDATs.
//! Keeping a function must also keep its unwind information, even though
//! there is no relocation pointing from the code to the unwind data.
//!
//! A breadth-first traversal would make all workers wait for each other
//! at each level of the call graph. The graph can be quite deep, and
//! there is often very little work at its first and last few levels.
//! Instead, each worker follows references using its own stack and
//! offers half its pending sections to another worker when it has enough
//! to spare. Even a long chain of calls uses bounded call stack space.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use mold_common::bytes::display;
use mold_common::{error, notice};
use rayon::prelude::*;

use crate::arch::Target;
use crate::context::Context;
use crate::input_files::FileId;
use crate::input_sections::SectionId;
use crate::symbol::{Origin, SymbolId};

fn mark<E: Target>(ctx: &Context<E>, id: SectionId, stack: &mut Vec<SectionId>) {
    let sec = ctx.section(id);
    if sec.discarded || sec.live.load(Relaxed) {
        return;
    }

    // A leaf can be marked by any number of threads. For other sections
    // only the first thread to set the live bit will visit the section.
    if sec.children.is_empty() && (sec.relocs.is_empty() || sec.is_metadata()) {
        sec.live.store(true, Relaxed);
    } else if !sec.live.swap(true, Relaxed) {
        stack.push(id);
    }
}

// Remember which imports need an IAT entry or a thunk. A reference to a
// locally defined dllimport symbol also keeps the definition itself alive.
fn mark_symbol<E: Target>(
    ctx: &Context<E>,
    mut id: SymbolId,
    missing: &AtomicBool,
    stack: &mut Vec<SectionId>,
) {
    loop {
        let sym = &ctx.symbols[ctx.canonical(id)];
        if sym.referenced.load(Relaxed) {
            return;
        }
        sym.referenced.store(true, Relaxed);
        match sym.origin {
            Origin::LocalImport(other) => {
                id = other;
                continue;
            }
            // The delay-load thunk calls the helper. Treat it as a
            // regular edge so a dead import cannot keep the helper alive.
            Origin::Import(file, _) if ctx.files[file.index()].is_delayed(&ctx.args) => {
                id = ctx.delay_helper.unwrap();
                continue;
            }
            Origin::Section(sec, _) if ctx.args.gc => mark(ctx, sec, stack),
            Origin::Undefined => missing.store(true, Relaxed),
            _ => (),
        }
        return;
    }
}

fn scan<E: Target>(
    ctx: &Context<E>,
    id: SectionId,
    missing: &AtomicBool,
    stack: &mut Vec<SectionId>,
) {
    let sec = ctx.section(id);
    let obj = &ctx.files[id.file.index()];
    if ctx.args.gc {
        for &child in &sec.children {
            mark(ctx, SectionId { file: id.file, index: child }, stack);
        }
    }
    if sec.is_metadata() {
        return;
    }
    for rel in sec.relocs {
        if rel.ty.get() == 0 {
            continue;
        }
        let raw = rel.symbol.get();
        let target = obj.symbols[raw as usize];
        if target.is_global() {
            mark_symbol(ctx, target, missing, stack);
        } else if ctx.args.gc
            && let Origin::Section(s, _) = obj.local_origin(id.file, raw)
        {
            mark(ctx, s, stack);
        }
    }
}

fn visit_batch<'scope, E: Target>(
    ctx: &'scope Context<E>,
    missing: &'scope AtomicBool,
    mut stack: Vec<SectionId>,
    scope: &rayon::Scope<'scope>,
) {
    let parallel = rayon::current_num_threads() > 1;
    while let Some(id) = stack.pop() {
        scan(ctx, id, missing, &mut stack);
        if parallel && stack.len() >= 64 {
            let batch = stack.split_off(stack.len() / 2);
            scope.spawn(move |scope| visit_batch(ctx, missing, batch, scope));
        }
    }
}

fn trace<E: Target>(ctx: &Context<E>) -> bool {
    const BLOCK: usize = 512;
    let missing = AtomicBool::new(false);
    rayon::scope(|scope| {
        let missing = &missing;
        scope.spawn(move |scope| {
            ctx.roots.par_chunks(BLOCK).for_each(|roots| {
                let mut stack = Vec::new();
                for &id in roots {
                    mark_symbol(ctx, id, missing, &mut stack);
                }
                visit_batch(ctx, missing, stack, scope);
            });
        });

        // A single object produced by LTO may contain most of the
        // program, so distribute even that file among workers.
        ctx.files
            .par_iter()
            .enumerate()
            .with_min_len(64)
            .filter(|(_, f)| f.alive && !f.sections.is_empty())
            .for_each(|(i, file)| {
                let id = FileId(i as u32);
                file.sections.par_chunks(BLOCK).enumerate().for_each(|(chunk, sections)| {
                    let mut stack = Vec::new();
                    for (j, sec) in sections.iter().enumerate() {
                        let sid = SectionId::new(id, chunk * BLOCK + j);
                        if !ctx.args.gc {
                            // /opt:noref keeps everything except discarded
                            // COMDATs. Scan references for imports and
                            // undefined symbols without following edges.
                            if !sec.discarded {
                                sec.live.store(true, Relaxed);
                                scan(ctx, sid, missing, &mut stack);
                            }
                        } else if !sec.is_comdat()
                            || sec.parent.is_none() && sec.name.starts_with(b".CRT")
                        {
                            // Keep the CRT's initializer lists intact. A
                            // registration can have no normal references.
                            mark(ctx, sid, &mut stack);
                        }
                    }
                    if !stack.is_empty() {
                        visit_batch(ctx, missing, stack, scope);
                    }
                });
            });
    });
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

pub fn gc_sections<E: Target>(ctx: &Context<E>) {
    let _t = ctx.timers.start("gc_sections");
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
    use crate::input_files::{Input, InputFile};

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
        f.sections[0].children = vec![1, 2, 3];
        f.symbols.push(missing);
        f.sections[2].relocs = leak([Reloc { symbol: U32::new(1), ..f.sections[2].relocs[0] }]);
        f.sections[3].discarded = true;
        ctx.files.push(f);
        assert!(!trace(&ctx));
        assert!(!ctx.files[0].sections[0].is_live());
        let sections = &ctx.files[1].sections;
        assert!(sections[0].is_live() && sections[1].is_live() && sections[2].is_live());
        assert!(!sections[3].is_live());
        assert!(ctx.symbols[import].referenced.load(Relaxed));
    }
}
