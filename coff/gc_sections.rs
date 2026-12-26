//! Mark sections reachable from entry points, exports and non-COMDAT
//! sections. In COFF, .pdata and .xdata are often associative COMDATs.
//! Keeping a function must also keep its unwind information, even though
//! there is no relocation pointing from the code to the unwind data.

use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use hashbrown::HashMap;
use mold_common::bytes::display;
use mold_common::{error, fatal, notice};
use rayon::prelude::*;

use crate::arch::Target;
use crate::context::Context;
use crate::input_sections::{InputSection, SectionId};
use crate::symbol::{Origin, SymbolId};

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
    let sections = ctx.par_objects().flat_map_iter(|(id, file)| {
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
) -> Result<(), String> {
    let sec = ctx.section(id);
    let file = &ctx.files[id.file.index()];
    let relocs = sec.relocs(file);
    if relocs.is_empty() {
        return Ok(());
    }
    let metadata = sec.is_metadata();
    for rel in relocs {
        if rel.ty.get() == 0 {
            continue;
        }
        let raw = rel.symbol.get();
        let target = match file.symbols.get(raw as usize) {
            Some(&id) if id != SymbolId::AUX => id,
            _ => {
                return Err(format!(
                    "{}: invalid relocation symbol index {raw}",
                    display(sec.name)
                ));
            }
        };
        // Base relocations are collected before we write any sections.
        // A zero-sized section has no writer to catch an invalid offset.
        let off = rel.offset.get();
        if off >= sec.size {
            return Err(format!("{}+{off:#x}: relocation offset out of bounds", display(sec.name)));
        }
        // Validate CodeView and DWARF relocations without following them.
        if metadata {
            continue;
        }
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
    Ok(())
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
    scan_relocations(ctx, id, missing, mark).unwrap_or_else(|e| fatal!("{}: {e}", file.input));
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
        ctx.par_objects().for_each(|(id, file)| {
            file.sections.par_iter().enumerate().for_each(|(j, sec)| {
                sec.live.store(true, Relaxed);
                scan_relocations(ctx, SectionId::new(id, j), &missing, |_| {})
                    .unwrap_or_else(|e| fatal!("{}: {e}", file.input));
            });
        });
    }
    missing.into_inner()
}

struct Undefined {
    id: SymbolId,
    references: Vec<(SectionId, u32)>,
    omitted: usize,
}

// A symbol table entry doesn't tell us where the reference came from.
// In particular, an earlier file may use the symbol only in dead code.
// Revisit live relocations in input order only after a failed link.
#[cold]
fn undefined_references<E: Target>(ctx: &Context<E>) -> Vec<Undefined> {
    let mut indices = HashMap::new();
    let mut errors = Vec::new();
    let mut add = |target, site| {
        let id = ctx.canonical(target);
        if ctx.symbols[id].origin != Origin::Undefined {
            return;
        }
        let i = *indices.entry(id).or_insert_with(|| {
            errors.push(Undefined { id, references: Vec::new(), omitted: 0 });
            errors.len() - 1
        });
        if let Some(site) = site {
            let err = &mut errors[i];
            if err.references.len() < 3 {
                err.references.push(site);
            } else {
                err.omitted += 1;
            }
        }
    };

    // A name can be required by /entry, /include or /export even
    // without any relocations. Report it once along with any callers.
    for id in ctx.resolution_roots() {
        add(id, None);
    }
    for &file_id in &ctx.object_ids {
        let file = &ctx.files[file_id.index()];
        for (j, sec) in file.sections.iter().enumerate().filter(|(_, s)| s.is_live_code_or_data()) {
            for rel in sec.relocs(file) {
                if rel.ty.get() == 0 {
                    continue;
                }
                let target = file.symbols[rel.symbol.get() as usize];
                if target.is_global() {
                    add(target, Some((SectionId::new(file_id, j), rel.offset.get())));
                }
            }
        }
    }
    errors
}

pub fn gc_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("gc_sections");
    // The delay helper participates in archive resolution but is only
    // reached by GC if a delayed import is live.
    let missing_helper = ctx
        .delay_helper
        .is_some_and(|id| ctx.symbols[ctx.canonical(id)].origin == Origin::Undefined);
    if trace(ctx) || missing_helper {
        for err in undefined_references(ctx) {
            let mut msg = format!("undefined symbol: {}", ctx.symbols[err.id]);
            for (sec, offset) in err.references {
                let input = ctx.files[sec.file.index()].input;
                let name = display(ctx.section(sec).name);
                write!(msg, "\n>>> referenced by {input}({name}+{offset:#x})").unwrap();
            }
            if err.omitted != 0 {
                write!(msg, "\n>>> referenced {} more times", err.omitted).unwrap();
            }
            error!("{msg}");
        }
    }
    error::checkpoint();

    // Even with /OPT:NOREF, a declaration alone doesn't need a slot.
    // Order slots by name so layout is independent of symbol table sharding.
    ctx.local_imports.retain(|&(id, _)| ctx.symbols[id].referenced.load(Relaxed));
    ctx.local_imports.par_sort_unstable_by_key(|&(id, _)| ctx.symbols[id].name);
    ctx.auto_import_copies.retain(|&(id, _)| ctx.symbols[id].referenced.load(Relaxed));
    ctx.auto_import_copies.par_sort_unstable_by_key(|&(id, _)| ctx.symbols[id].name);

    if ctx.args.verbose {
        let n: usize = ctx
            .par_objects()
            .map(|(_, f)| f.sections.iter().filter(|s| s.is_live_code_or_data()).count())
            .sum();
        notice!("mold: {n} live input sections");
    }
}

#[cfg(test)]
mod tests {
    use mold_common::mem::leak_bytes;

    use super::*;
    use crate::arch::X86_64;
    use crate::coff::*;
    use crate::input_files::{FileId, Input, InputFile};

    // Each COMDAT has one REL32 relocation at the given offset and symbol index.
    fn object(target: SymbolId, parts: &[(&[u8], u32, u32)]) -> InputFile {
        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(parts.len() as u16),
            ..Default::default()
        };
        // All test sections share the same bytes. The REL32 at offset 7
        // occupies the last four bytes.
        let offset = size_of::<FileHeader>() + size_of::<SectionHeader>() * parts.len();
        let mut buf = header.as_bytes().to_vec();
        for (i, &(name, _, _)) in parts.iter().enumerate() {
            let mut section = SectionHeader {
                size: U32::new(11),
                data_offset: U32::new(offset as u32),
                num_relocs: U16::new(1),
                reloc_offset: U32::new((offset + 11 + i * size_of::<Reloc>()) as u32),
                characteristics: U32::new(IMAGE_SCN_LNK_COMDAT),
                ..Default::default()
            };
            section.name[..name.len()].copy_from_slice(name);
            buf.extend_from_slice(section.as_bytes());
        }
        buf.extend_from_slice(&[0; 11]);
        for &(_, offset, symbol) in parts {
            let rel = Reloc {
                offset: U32::new(offset),
                symbol: U32::new(symbol),
                ty: U16::new(IMAGE_REL_AMD64_REL32),
            };
            buf.extend_from_slice(rel.as_bytes());
        }
        let input = Input { name: b"gc.obj", archive: None, data: leak_bytes(buf) };
        let mut file = InputFile::parse::<X86_64>(input, false).unwrap();
        file.parse_sections().unwrap();
        file.symbols.push(target);
        file
    }

    #[test]
    fn relocation_bounds() {
        let header = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(1),
            num_symbols: U32::new(2),
            symbol_offset: U32::new(70),
            ..Default::default()
        };
        let symbol = Symbol16 {
            name: *b".bss\0\0\0\0",
            section_number: U16::new(1),
            storage_class: IMAGE_SYM_CLASS_STATIC,
            num_aux: 1,
            ..Default::default()
        };
        let scan = |size, offset, index, ty| {
            let section = SectionHeader {
                name: symbol.name,
                size: U32::new(size),
                num_relocs: U16::new(1),
                reloc_offset: U32::new(60),
                characteristics: U32::new(IMAGE_SCN_CNT_UNINITIALIZED_DATA),
                ..Default::default()
            };
            let rel = Reloc { offset: U32::new(offset), symbol: U32::new(index), ty: U16::new(ty) };
            let buf = [
                header.as_bytes(),
                section.as_bytes(),
                rel.as_bytes(),
                symbol.as_bytes(),
                &[0; 18],
                &[0; 4],
            ]
            .concat();
            let input = Input { name: b"bounds.obj", archive: None, data: leak_bytes(buf) };
            let mut file = InputFile::parse::<X86_64>(input, false)?;
            file.parse_sections()?;
            let mut ctx = Context::<X86_64>::new(Default::default());
            ctx.push_object(file);
            let id = SectionId::new(FileId(0), 0);
            scan_relocations(&ctx, id, &AtomicBool::new(false), |_| {})
        };
        let ty = IMAGE_REL_AMD64_ADDR64;
        assert!(scan(8, 0, 0, ty).is_ok());
        assert!(scan(0, 0, 0, ty).unwrap_err().contains("offset out of bounds"));
        assert!(scan(8, 8, 0, ty).unwrap_err().contains("offset out of bounds"));
        assert!(scan(8, 0, 1, ty).unwrap_err().contains("invalid relocation symbol"));
        assert!(scan(8, 0, 2, ty).unwrap_err().contains("invalid relocation symbol"));
        assert!(scan(0, u32::MAX, u32::MAX, IMAGE_REL_AMD64_ABSOLUTE).is_ok());
    }

    #[test]
    fn metadata_relocations() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        let missing = ctx.symbols.intern(b"missing");
        ctx.push_object(object(
            missing,
            &[(b".debug$S", 7, 0), (b".debug$S", 7, 1), (b".debug$S", 11, 0)],
        ));
        let undefined = AtomicBool::new(false);
        let scan = |i| {
            scan_relocations(&ctx, SectionId::new(FileId(0), i), &undefined, |_| unreachable!())
        };
        scan(0).unwrap();
        assert!(!undefined.load(Relaxed));
        assert!(!ctx.symbols[missing].referenced.load(Relaxed));
        assert!(scan(1).unwrap_err().contains("invalid relocation symbol"));
        assert!(scan(2).unwrap_err().contains("offset out of bounds"));
    }

    #[test]
    fn live_references() {
        for gc in [true, false] {
            let mut ctx = Context::<X86_64>::new(Default::default());
            ctx.args.gc = gc;
            let target = ctx.symbols.intern(b"missing");
            let alias = ctx.symbols.intern(b"alias");
            ctx.symbols[alias].origin = Origin::Alias(target);
            ctx.push_object(object(target, &[(b".text", 7, 0)]));
            ctx.push_object(object(alias, &[(b".text", 7, 0)]));
            ctx.push_object(object(target, &[(b".CRT$XCU", 7, 0)]));
            let start = ctx.symbols.intern(b"start");
            ctx.symbols[start].origin = Origin::Section(SectionId::new(FileId(1), 0), 0);
            ctx.roots.push(start);
            assert!(trace(&ctx));
            assert!(ctx.files[2].sections[0].is_live());
            let errors = undefined_references(&ctx);
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].id, target);
            let expected: Vec<_> =
                (u32::from(gc)..3).map(|i| (SectionId::new(FileId(i), 0), 7)).collect();
            assert_eq!(errors[0].references, expected);
            assert_eq!(errors[0].omitted, 0);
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
        ctx.push_object(object(missing, &[(b".text", 7, 0)]));
        let mut f = object(
            import,
            &[(b".text", 7, 0), (b".pdata", 7, 0), (b".debug$S", 7, 1), (b".xdata", 7, 0)],
        );
        f.add_child(0, 2);
        f.add_child(0, 1);
        f.symbols.push(missing);
        ctx.push_object(f);
        assert!(!trace(&ctx));
        assert!(!ctx.files[0].sections[0].is_live());
        let sections = &ctx.files[1].sections;
        assert!(sections[0].is_live() && sections[1].is_live() && sections[2].is_live());
        assert!(!sections[3].is_live());
        assert!(ctx.symbols[import].referenced.load(Relaxed));
    }
}
