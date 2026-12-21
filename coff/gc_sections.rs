//! Mark sections reachable from entry points, exports and non-COMDAT
//! sections. In COFF, .pdata and .xdata are often associative COMDATs:
//! keeping a function must also keep its unwind information, even though
//! there is no relocation pointing from the code to the unwind data.

use std::sync::atomic::Ordering::Relaxed;

use mold_common::bytes::display;
use mold_common::{error, notice};
use rayon::prelude::*;

use crate::arch::Target;
use crate::context::Context;
use crate::input_files::FileId;
use crate::input_sections::SectionId;
use crate::symbol::{Origin, SymbolId};

fn mark<E: Target>(ctx: &Context<E>, id: SectionId, queue: &mut Vec<SectionId>) {
    let sec = ctx.section(id);
    if !sec.discarded && !sec.live.load(Relaxed) && !sec.live.swap(true, Relaxed) {
        queue.push(id);
    }
}

fn mark_symbol<E: Target>(ctx: &Context<E>, id: SymbolId, queue: &mut Vec<SectionId>) {
    let sym = &ctx.symbols[ctx.canonical(id)];
    if !sym.referenced.load(Relaxed) {
        sym.referenced.store(true, Relaxed);
    }
    match sym.origin {
        Origin::Section(sec, _) => mark(ctx, sec, queue),
        Origin::LocalImport(other) => mark_symbol(ctx, other, queue),
        _ => (),
    }
}

fn scan<E: Target>(ctx: &Context<E>, id: SectionId, queue: &mut Vec<SectionId>) {
    let sec = ctx.section(id);
    let obj = &ctx.files[id.file.index()];
    for &child in &sec.children {
        mark(ctx, SectionId { file: id.file, index: child }, queue);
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
            mark_symbol(ctx, target, queue);
        } else if let Origin::Section(s, _) = obj.local_origin(id.file, raw) {
            mark(ctx, s, queue);
        }
    }
}

pub fn gc_sections<E: Target>(ctx: &Context<E>) {
    let _t = ctx.timers.start("gc_sections");
    let mut batch = ctx
        .files
        .par_iter()
        .enumerate()
        .filter(|(_, f)| f.alive)
        .fold(Vec::new, |mut out, (i, file)| {
            let id = FileId(i as u32);
            for (j, sec) in file.sections.iter().enumerate() {
                // Keep the CRT's initializer lists intact. A compiler can
                // emit a registration record without any normal references.
                if !ctx.args.gc
                    || !sec.is_comdat()
                    || sec.parent.is_none() && sec.name.starts_with(b".CRT")
                {
                    mark(ctx, SectionId::new(id, j), &mut out);
                }
            }
            out
        })
        .reduce(Vec::new, |mut a, b| {
            a.extend(b);
            a
        });

    for &id in &ctx.roots {
        mark_symbol(ctx, id, &mut batch);
    }
    while !batch.is_empty() {
        batch = batch
            .into_par_iter()
            .fold(Vec::new, |mut out, id| {
                scan(ctx, id, &mut out);
                out
            })
            .reduce(Vec::new, |mut a, b| {
                a.extend(b);
                a
            });
    }

    // Report only live references. Arrange diagnostics in input order
    // even if a number of threads found the same undefined symbol.
    let mut missing = hashbrown::HashSet::new();
    for file in ctx.files.iter().filter(|file| file.alive) {
        for g in &file.globals {
            let id = ctx.canonical(g.id);
            let sym = &ctx.symbols[id];
            if sym.origin == Origin::Undefined && sym.referenced.load(Relaxed) && missing.insert(id)
            {
                error!("undefined symbol: {}\n>>> referenced by {}", display(sym.name), file.input);
            }
        }
    }
    error::checkpoint();
    if ctx.args.verbose {
        let n = ctx.files.iter().flat_map(|f| &f.sections).filter(|s| s.is_output()).count();
        notice!("mold: {n} live input sections");
    }
}
