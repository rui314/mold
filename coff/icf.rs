//! COFF section selection and graph construction for identical code folding.
//!
//! A function and its unwind information form a cycle. A .pdata record
//! refers to the function, and the function must only be folded if its
//! associated .pdata and .xdata records agree. Include the association
//! as an edge in the opposite direction. The same graph algorithm then
//! handles these cycles and ordinary recursive calls.

use std::sync::atomic::Ordering::Relaxed;

use mold_common::icf::{self, Digest, Icf, finish_digest};
use mold_common::perf::Counter;
use mold_common::siphash::SipHash13_128;
use mold_common::{fatal, notice};
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::output_section::output_name;
use crate::coff::*;
use crate::context::Context;
use crate::input_files::{FileId, InputFile};
use crate::input_sections::{InputSection, SectionId};
use crate::symbol::{Origin, SymbolId};

/// Only section type and permissions are significant. The surviving
/// section gets the largest alignment required by any member.
fn flags(sec: &InputSection) -> u32 {
    sec.flags
        & (IMAGE_SCN_CNT_CODE
            | IMAGE_SCN_CNT_INITIALIZED_DATA
            | IMAGE_SCN_CNT_UNINITIALIZED_DATA
            | IMAGE_SCN_MEM_READ
            | IMAGE_SCN_MEM_WRITE
            | IMAGE_SCN_MEM_EXECUTE
            | IMAGE_SCN_MEM_DISCARDABLE
            | IMAGE_SCN_MEM_SHARED
            | IMAGE_SCN_MEM_NOT_CACHED
            | IMAGE_SCN_MEM_NOT_PAGED)
}

fn is_eligible<E: Target>(ctx: &Context<E>, sec: &InputSection) -> bool {
    if !sec.is_comdat()
        || !sec.is_output()
        || sec.data.is_empty()
        || flags(sec) & (IMAGE_SCN_MEM_WRITE | IMAGE_SCN_CNT_UNINITIALIZED_DATA) != 0
    {
        return false;
    }
    let name = sec.name.split(|&b| b == b'$').next().unwrap();
    // The number of CRT registrations matters, and the TLS template
    // is copied to writable memory for each thread.
    if matches!(name, b".CRT" | b".tls" | b".ctors" | b".dtors") {
        return false;
    }
    // /section applies to the output name after /merge.
    let overrides = &ctx.args.directives.section_flags;
    if !overrides.is_empty()
        && let Some(flags) = overrides.get(output_name(&ctx.args, name))
        && flags & IMAGE_SCN_MEM_WRITE != 0
    {
        return false;
    }

    // /opt:icf permits folding even address-taken functions, unwind
    // tables and vtables. Other read-only data needs an explicit
    // indication that its address is insignificant.
    !sec.address_taken.load(Relaxed)
        || flags(sec) & IMAGE_SCN_MEM_EXECUTE != 0
        || matches!(name, b".pdata" | b".xdata")
        || sec.global_leader().is_some_and(|sym| {
            let name = ctx.symbols[sym].name;
            name.starts_with(b"??_7") || name.starts_with(b"_ZTV")
        })
}

// .llvm_addrsig is a stream of ULEB128 COFF symbol indices.
fn read_index(data: &mut &[u8]) -> Option<u32> {
    let mut value = 0;
    for shift in [0, 7, 14, 21, 28] {
        let (&byte, rest) = data.split_first()?;
        *data = rest;
        if shift == 28 && byte > 15 {
            return None;
        }
        value |= u32::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

fn compute_address_significance<E: Target>(ctx: &Context<E>) {
    let _t = ctx.timer("compute_address_significance");
    let visit = |origin| {
        if let Origin::Section(id, _) = origin {
            ctx.section(id).address_taken.store(true, Relaxed);
        }
    };

    // GC already checked every live relocation. An unused weak alias
    // cycle has no target whose address needs to be protected.
    let visit_global = |id| {
        if let Some(target) = ctx.try_canonical(id) {
            visit(ctx.symbols[target].origin);
        }
    };

    // Exports may be used in another image. The linker takes the
    // address of a local import's target even if no input object
    // mentions that symbol in its .llvm_addrsig table.
    let imports = ctx.local_imports.iter().map(|&(_, target)| target);
    for id in ctx.roots.iter().copied().chain(imports) {
        visit(ctx.symbols[ctx.canonical(id)].origin);
    }
    ctx.par_objects().for_each(|(id, file)| {
        if file.sections.is_empty() {
            return;
        }
        if let Some(sec) = file.sections.iter().find(|s| s.name == b".llvm_addrsig") {
            let mut data = sec.data;
            while !data.is_empty() {
                let Some(index) = read_index(&mut data) else {
                    fatal!("{}: malformed .llvm_addrsig", file.input);
                };
                if file.symbols.get(index as usize).is_none_or(|s| *s == SymbolId::AUX) {
                    fatal!("{}: invalid symbol index {index} in .llvm_addrsig", file.input);
                }
                let sym = file.symbols[index as usize];
                if sym.is_global() {
                    visit_global(sym);
                } else {
                    visit(file.local_origin(id, index));
                }
            }
        } else {
            // No table: conservatively protect all definitions and
            // everything referenced by the file, including other files'
            // definitions of weak aliases.
            for sec in &file.sections {
                sec.address_taken.store(true, Relaxed);
            }
            for (id, _) in file.global_symbols() {
                visit_global(id);
            }
        }
    });
}

fn gather_sections<E: Target>(ctx: &Context<E>) -> Vec<SectionId> {
    let _t = ctx.timer("gather_sections");

    let counts: Vec<usize> = ctx
        .par_objects()
        .map(|(_, file)| {
            let mut count = 0;
            for sec in &file.sections {
                if is_eligible(ctx, sec) {
                    sec.set_icf_index(0);
                    count += 1;
                }
            }
            count
        })
        .collect();

    let init = SectionId::new(FileId(0), 0);
    icf::collect_sections(&counts, init, |i, base, out| {
        let id = ctx.object_ids[i];
        let mut local = 0;
        for (j, sec) in ctx.files[id.index()].sections.iter().enumerate() {
            if sec.icf_index().is_some() {
                sec.set_icf_index(base + local as u32);
                out[local] = SectionId::new(id, j);
                local += 1;
            }
        }
        debug_assert_eq!(local, out.len());
    })
}

// Match associated COMDATs by name, breaking ties in input order.
// Ignore CodeView records. Normally a function has at most two other
// children, .pdata and .xdata, so avoid a heap allocation in that case.
fn for_each_child(file: &InputFile, sec: &InputSection, mut f: impl FnMut(u32)) {
    let mut children = file.children(sec).filter(|&i| file.sections[i as usize].is_output());
    let Some(a) = children.next() else { return };
    let Some(b) = children.next() else { return f(a) };
    let key = |i: u32| (file.sections[i as usize].name, i);
    if let Some(c) = children.next() {
        let mut ids = vec![a, b, c];
        ids.extend(children);
        ids.sort_unstable_by_key(|&i| key(i));
        ids.into_iter().for_each(f);
    } else if key(a) < key(b) {
        f(a);
        f(b);
    } else {
        f(b);
        f(a);
    }
}

impl<E: Target> Icf for Context<E> {
    type Section = SectionId;

    fn leader_key(&self, id: SectionId) -> impl Ord {
        id
    }

    fn compute_digest(&self, key: &[u8; 16], id: SectionId, edges: &mut Vec<u32>) -> Digest {
        let file = &self.files[id.file.index()];
        let sec = self.section(id);
        let mut h = SipHash13_128::new(key);

        // A section outside the graph is identified by its own ID.
        // For a candidate, record the edge and hash its position here.
        let mut hash_section = |h: &mut SipHash13_128, target: SectionId| {
            if let Some(index) = self.section(target).icf_index() {
                edges.push(index);
                h.update(b"1");
            } else {
                h.update(b"2");
                h.update_u64(target.encode());
            }
        };

        h.update(&sec.name.len().to_ne_bytes());
        h.update(sec.name);
        h.update(&flags(sec).to_ne_bytes());
        h.update(&sec.data.len().to_ne_bytes());
        h.update(sec.data);

        // COFF addends are already in the section contents. A symbol's
        // offset into its section still distinguishes two references.
        for rel in sec.relocs {
            let ty = rel.ty.get();
            if ty == 0 {
                continue;
            }
            h.update(&ty.to_ne_bytes());
            h.update(&rel.offset.get().to_ne_bytes());
            let raw = rel.symbol.get();
            let sym = file.symbols[raw as usize];
            let (sym, origin) = if sym.is_global() {
                let target = self.canonical(sym);
                (target, self.symbols[target].origin)
            } else {
                (sym, file.local_origin(id.file, raw))
            };
            match origin {
                Origin::Section(target, offset) => {
                    hash_section(&mut h, target);
                    h.update(&offset.to_ne_bytes());
                }
                Origin::Absolute(value) => {
                    h.update(b"3");
                    h.update(&value.to_ne_bytes());
                }
                _ if sym.is_global() => {
                    // Imports and linker-defined symbols such as
                    // __ImageBase get their addresses after ICF.
                    h.update(b"4");
                    h.update(&sym.raw().to_ne_bytes());
                }
                _ => {
                    h.update(b"5");
                    h.update(&id.file.0.to_ne_bytes());
                    h.update(&raw.to_ne_bytes());
                }
            }
        }

        // Type zero is a no-op and cannot appear in the stream above.
        // Use it to delimit relocations from associated sections.
        h.update(&0u16.to_ne_bytes());
        for_each_child(file, sec, |index| {
            hash_section(&mut h, SectionId { file: id.file, index });
        });
        finish_digest(h)
    }

    fn set_leader(&self, id: SectionId, leader: SectionId) {
        if id != leader {
            self.section(id).set_replacement(leader);
        }
    }
}

pub fn fold_identical_sections<E: Target>(ctx: &Context<E>) {
    compute_address_significance(ctx);
    let _t = ctx.timer("icf");
    let sections = gather_sections(ctx);
    icf::find_leaders(ctx, &ctx.timers, &sections);

    // CodeView and Guard CF still refer to the original sections.
    // Preserve those sections, but give each the address of its leader
    // during layout. The leader must satisfy every member's alignment.
    let _t = ctx.timer("update_alignment");
    let folded: usize = sections
        .par_iter()
        .map(|&id| {
            let sec = ctx.section(id);
            if let Some(leader) = sec.replacement() {
                ctx.section(leader).update_alignment(sec.alignment());
                1
            } else {
                0
            }
        })
        .sum();

    static ELIGIBLE: Counter = Counter::new("icf_eligibles");
    static ELIMINATED: Counter = Counter::new("icf_eliminated");
    ELIGIBLE.add(sections.len() as i64);
    ELIMINATED.add(folded as i64);
    if ctx.args.verbose {
        notice!("mold: folded {folded} of {} eligible COMDAT sections", sections.len());
    }
}

#[cfg(test)]
mod tests {
    use mold_common::mem::leak_bytes;

    use super::*;
    use crate::arch::X86_64;
    use crate::chunks::output_section::{CODE, DATA, RDATA};
    use crate::input_files::Input;

    // One local symbol per section, in section order. The relocation
    // targets in each row are zero-based indices into this symbol table.
    fn object(parts: &[(&'static [u8], &[u32])]) -> InputFile {
        let mut buf = vec![0; 20 + 40 * parts.len()];
        for (i, &(name, refs)) in parts.iter().enumerate() {
            let flags = match name {
                b".data" => DATA,
                _ if name.starts_with(b".text") => CODE,
                _ => RDATA,
            };
            let hdr = SectionHeader {
                size: U32::new(12),
                data_offset: U32::new(buf.len() as u32),
                reloc_offset: U32::new(buf.len() as u32 + 12),
                num_relocs: U16::new(refs.len() as u16),
                characteristics: U32::new(IMAGE_SCN_LNK_COMDAT | flags),
                ..Default::default()
            };
            hdr.write(&mut buf[20 + 40 * i..]);
            buf.extend_from_slice(&[0; 12]);
            for (j, &target) in refs.iter().enumerate() {
                let rel = Reloc {
                    offset: U32::new(4 * j as u32),
                    symbol: U32::new(target),
                    ty: U16::new(IMAGE_REL_AMD64_ADDR32NB),
                };
                buf.extend_from_slice(rel.as_bytes());
            }
        }
        let hdr = FileHeader {
            machine: U16::new(IMAGE_FILE_MACHINE_AMD64),
            num_sections: U16::new(parts.len() as u16),
            symbol_offset: U32::new(buf.len() as u32),
            num_symbols: U32::new(parts.len() as u32),
            ..Default::default()
        };
        hdr.write(&mut buf);
        for i in 0..parts.len() {
            let sym = Symbol16 {
                section_number: U16::new(i as u16 + 1),
                storage_class: IMAGE_SYM_CLASS_STATIC,
                ..Default::default()
            };
            buf.extend_from_slice(sym.as_bytes());
        }
        buf.extend_from_slice(&4u32.to_le_bytes());
        let input = Input { name: b"icf.obj", archive: None, data: leak_bytes(buf) };
        let mut file = InputFile::parse::<X86_64>(input, false).unwrap();
        file.parse_sections().unwrap();
        for (s, &(name, _)) in file.sections.iter_mut().zip(parts) {
            s.name = name;
            s.live.store(true, Relaxed);
        }
        file
    }

    fn first(index: usize) -> SectionId {
        SectionId::new(FileId(0), index)
    }

    #[test]
    fn unwind_associations_and_alignment() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        for i in 0..3 {
            let mut f = object(&[
                (b".text", &[0]),
                (b".pdata", &[0, 0, 2]),
                (b".xdata", &[]),
                (b".debug$S", &[]),
            ]);
            let children = if i == 1 { [3, 2, 1] } else { [1, 2, 3] };
            for child in children {
                f.add_child(0, child);
            }
            for s in &mut f.sections[1..] {
                s.associative = true;
            }
            ctx.push_object(f);
        }
        ctx.files[1].sections[0].update_alignment(64);
        ctx.files[1].sections[3].data = &[1; 12];
        ctx.files[2].sections[2].data = &[2; 12];
        fold_identical_sections(&ctx);
        assert_eq!(ctx.section(first(0)).alignment(), 64);
        for i in 0..3 {
            let s = &ctx.files[1].sections[i];
            assert!(s.is_live() && !s.is_output());
            assert_eq!(s.replacement(), Some(first(i)));
            assert!(ctx.section(first(i)).is_output());
            assert!(ctx.files[2].sections[i].is_output());
        }
    }

    #[test]
    fn refine_cycles_until_stable() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        // Each file forms a cycle spanning two ICF blocks. A differing
        // addend in the last section must propagate across the boundary.
        const N: usize = 67;
        let edges: Vec<_> = (0..N).map(|i| [((i + 1) % N) as u32]).collect();
        let parts: Vec<_> = edges.iter().map(|e| (b".text".as_slice(), e.as_slice())).collect();
        for _ in 0..3 {
            ctx.push_object(object(&parts));
        }
        ctx.files[0].sections[N - 1].data = &[1; 12];
        ctx.files[1].sections[N - 1].data = &[1; 12];
        ctx.files[2].sections[N - 1].data = &[2; 12];
        fold_identical_sections(&ctx);
        for i in 0..N {
            assert!(ctx.section(first(i)).is_output());
            assert_eq!(ctx.files[1].sections[i].replacement(), Some(first(i)));
            assert!(ctx.files[2].sections[i].is_output());
        }
    }

    #[test]
    fn relocation_targets() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        ctx.push_object(object(&[
            (b".data", &[]),
            (b".text", &[0]),
            (b".text", &[2]),
            (b".text", &[3]),
            (b".text", &[4]),
            (b".text", &[5]),
            (b".text", &[6]),
            (b".text$A", &[0]),
            (b".data", &[]),
            (b".data", &[]),
            (b".text", &[10]),
            (b".text", &[11]),
            (b".text", &[12]),
        ]));
        let mut define = |i, origin| {
            let id = ctx.symbols.intern(format!("sym{i}").as_bytes());
            ctx.symbols[id].origin = origin;
            ctx.files[0].symbols[i] = id;
            id
        };
        define(2, Origin::Section(first(0), 0));
        define(3, Origin::Section(first(0), 4));
        let var = define(4, Origin::Section(first(8), 0));
        define(5, Origin::Section(first(9), 0));
        define(6, Origin::Alias(var));
        let import = define(10, Origin::Import(FileId(0), true));
        define(11, Origin::Alias(import));
        define(12, Origin::Import(FileId(0), true));
        fold_identical_sections(&ctx);
        assert_eq!(ctx.section(first(2)).replacement(), Some(first(1)));
        assert_eq!(ctx.section(first(6)).replacement(), Some(first(4)));
        assert_eq!(ctx.section(first(11)).replacement(), Some(first(10)));
        for i in [0, 1, 3, 4, 5, 7, 8, 9, 10, 12] {
            assert!(ctx.section(first(i)).is_output());
        }
    }

    #[test]
    fn address_significance_and_special_sections() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        let mut f = object(&[
            (b".rdata", &[]),
            (b".rdata", &[]),
            (b".rdata", &[]),
            (b".rdata", &[]),
            (b".data", &[]),
            (b".data", &[]),
            (b".CRT$XCU", &[]),
            (b".CRT$XCU", &[]),
            (b".text", &[]),
            (b".text", &[]),
            (b".llvm_addrsig", &[]),
        ]);
        f.sections[10].data = &[2];
        ctx.push_object(f);
        ctx.push_object(object(&[(b".rdata", &[])]));
        let exported = ctx.symbols.intern(b"exported");
        ctx.symbols[exported].origin = Origin::Section(first(3), 0);
        ctx.roots.push(exported);
        ctx.args.directives.merges.insert(".text".into(), ".custom".into());
        ctx.args.directives.section_flags.insert(".custom".into(), IMAGE_SCN_MEM_WRITE);
        fold_identical_sections(&ctx);
        assert_eq!(ctx.section(first(1)).replacement(), Some(first(0)));
        for i in 2..10 {
            assert!(ctx.section(first(i)).is_output());
        }
        assert!(ctx.files[1].sections[0].is_output());
    }

    #[test]
    fn fixed_and_foldable_references() {
        // The same edge and fixed target at opposite relocation offsets
        // are not interchangeable. Ignore type-zero padding entirely.
        let mut ctx = Context::<X86_64>::new(Default::default());
        ctx.push_object(object(&[
            (b".data", &[]),
            (b".text", &[]),
            (b".text", &[0, 1]),
            (b".text", &[1, 0]),
            (b".text", &[0, 1, 2]),
        ]));
        let mut rels = ctx.files[0].sections[4].relocs.to_vec();
        rels[2].ty = U16::new(0);
        rels[2].symbol = U32::new(u32::MAX);
        ctx.files[0].sections[4].relocs = rels.leak();
        fold_identical_sections(&ctx);
        assert!(ctx.section(first(2)).is_output());
        assert!(ctx.section(first(3)).is_output());
        assert_eq!(ctx.section(first(4)).replacement(), Some(first(2)));
    }

    #[test]
    fn addrsig_uleb() {
        assert_eq!(read_index(&mut &[0x80, 1][..]), Some(128));
        assert_eq!(read_index(&mut &[0xff, 0xff, 0xff, 0xff, 15][..]), Some(u32::MAX));
        assert_eq!(read_index(&mut &[0xff, 0xff, 0xff, 0xff, 16][..]), None);
        assert_eq!(read_index(&mut &[0x80][..]), None);
    }
}
