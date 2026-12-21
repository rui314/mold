//! Identical COMDAT folding (ICF).
//!
//! If two read-only COMDATs have the same contents, the linker can
//! sometimes keep just one copy and redirect references to it. The
//! interesting question is what it means for two relocations to be
//! identical. Consider these two pairs of mutually recursive functions.
//!
//!   void A() { B(); }     void C() { D(); }
//!   void B() { A(); }     void D() { C(); }
//!
//! A and C call different functions. But if we fold B and D together,
//! the calls become identical, which in turn justifies folding A and C.
//! Such cycles are common even in non-recursive code on Windows. A
//! function's .pdata record refers to its code, and we can only fold
//! the code if the associated unwind records agree.
//!
//! Treat the input sections as vertices of a graph, with an edge for
//! each relocation to another section and each COMDAT association.
//! Initially group sections by the parts that cannot change, such as
//! their contents and the types and offsets of their relocations.
//! Then split each group according to the groups its edges point to.
//! When a round makes no splits, each group is interchangeable even
//! after relocation. Choosing the first input section in each group
//! makes the result independent of the order the workers ran in.

use std::cmp::Ordering;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::Ordering::Relaxed;

use mold_common::{fatal, notice};
use portable_atomic::AtomicU64;
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::arch::Target;
use crate::chunks::output_section::output_name;
use crate::coff::*;
use crate::context::Context;
use crate::input_files::FileId;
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

fn is_eligible<E: Target>(ctx: &Context<E>, sec: &InputSection, significant: bool) -> bool {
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
    // /section applies to the output name after /merge. The last
    // directive for a given output section wins.
    let overrides = &ctx.args.directives.section_flags;
    if !overrides.is_empty() {
        let dest = output_name(&ctx.args, name);
        if let Some((_, flags)) = overrides.iter().rev().find(|(s, _)| s.as_bytes() == dest)
            && flags & IMAGE_SCN_MEM_WRITE != 0
        {
            return false;
        }
    }

    // /opt:icf permits folding even address-taken functions, unwind
    // tables and vtables. Other read-only data needs an explicit
    // indication that its address is insignificant.
    !significant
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

fn mark_significant<E: Target>(ctx: &Context<E>, mark: impl Fn(SectionId) + Sync) {
    let visit = |origin| {
        if let Origin::Section(id, _) = origin {
            mark(id);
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
    ctx.files.par_iter().enumerate().for_each(|(i, file)| {
        if file.sections.is_empty() {
            return;
        }
        let id = FileId(i as u32);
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
            for index in 0..file.sections.len() {
                mark(SectionId::new(id, index));
            }
            for sym in &file.globals {
                visit_global(sym.id);
            }
        }
    });
}

#[inline]
fn encode(id: SectionId) -> u64 {
    (u64::from(id.file.0) << 32) | u64::from(id.index)
}

#[inline]
fn decode(key: u64) -> SectionId {
    SectionId { file: FileId((key >> 32) as u32), index: key as u32 }
}

// An in-section symbol contributes an offset here and an edge to the
// graph. Compare absolute symbols by value. For symbols whose values
// are not yet known (e.g. guard tables), compare identities instead.
// The addends are part of the section contents.
#[derive(Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Referent {
    Section(u32),
    Absolute(u32),
    Global(SymbolId),
    Local(FileId, u32),
}

fn relocations<E: Target>(
    ctx: &Context<E>,
    id: SectionId,
    mut edge: impl FnMut(SectionId),
) -> impl Iterator<Item = (u32, u16, Referent)> {
    let file = &ctx.files[id.file.index()];
    ctx.section(id).relocs.iter().filter_map(move |r| {
        if r.ty.get() == 0 {
            return None;
        }
        let raw = r.symbol.get();
        let target = match ctx.origin(id.file, raw) {
            Origin::Section(target, offset) => {
                edge(target);
                Referent::Section(offset)
            }
            Origin::Absolute(value) => Referent::Absolute(value),
            _ => {
                let sym = file.symbols[raw as usize];
                if sym.is_global() {
                    Referent::Global(ctx.canonical(sym))
                } else {
                    Referent::Local(id.file, raw)
                }
            }
        };
        Some((r.offset.get(), r.ty.get(), target))
    })
}

fn compare_static<E: Target>(ctx: &Context<E>, a: SectionId, b: SectionId) -> Ordering {
    let x = ctx.section(a);
    let y = ctx.section(b);
    (x.name, flags(x), x.data)
        .cmp(&(y.name, flags(y), y.data))
        .then_with(|| relocations(ctx, a, |_| {}).cmp(relocations(ctx, b, |_| {})))
}

/// A hash until the initial partition, then the encoded ID of the
/// earliest section in the class.
struct Vertex {
    key: u64,
    id: SectionId,
    first_edge: u32,
    num_edges: u32,
}

struct Graph {
    /// First section index of each file in the flat class table.
    base: Vec<u32>,
    /// Only the sections eligible for folding have vertices. All other
    /// sections keep unique class IDs so that references to them must
    /// match exactly.
    classes: Vec<AtomicU64>,
    /// Edges are 32-bit indices into classes, so refinement only reads
    /// the graph and doesn't touch the original objects or symbol table.
    edges: Vec<u32>,
}

impl Graph {
    fn new<E: Target>(ctx: &Context<E>) -> Self {
        let mut total = 0u32;
        let mut base = Vec::with_capacity(ctx.files.len());
        for file in &ctx.files {
            base.push(total);
            total = total
                .checked_add(file.sections.len() as u32)
                .unwrap_or_else(|| fatal!("too many input sections for ICF"));
        }
        let classes = (0..total).map(|_| AtomicU64::new(0)).collect();
        Self { base, classes, edges: Vec::new() }
    }

    fn index(&self, id: SectionId) -> u32 {
        self.base[id.file.index()] + id.index
    }

    fn gather_sections<E: Target>(&self, ctx: &Context<E>) -> Vec<Vertex> {
        let _t = ctx.timer("gather_sections");

        // An object without .llvm_addrsig can protect data in another
        // object. Finish marking before reusing this table for classes.
        mark_significant(ctx, |id| self.classes[self.index(id) as usize].store(1, Relaxed));
        ctx.files
            .par_iter()
            .enumerate()
            .flat_map_iter(|(i, file)| {
                file.sections.iter().enumerate().filter_map(move |(j, sec)| {
                    let id = SectionId::new(FileId(i as u32), j);
                    let class = &self.classes[self.index(id) as usize];
                    if !is_eligible(ctx, sec, class.load(Relaxed) != 0) {
                        class.store(encode(id), Relaxed);
                        return None;
                    }
                    // Reserve one slot for each possible edge. We learn
                    // which relocations actually refer to sections when
                    // we compute the digest.
                    let num_edges = u32::try_from(sec.relocs.len() + file.children(sec).count())
                        .unwrap_or_else(|_| fatal!("{}: too many ICF edges", file.input));
                    Some(Vertex { key: 0, id, first_edge: 0, num_edges })
                })
            })
            .collect()
    }

    fn gather_edges<E: Target>(&mut self, ctx: &Context<E>, vertices: &mut [Vertex]) {
        let _t = ctx.timer("gather_edges");

        let mut len = 0u32;
        for v in vertices.iter_mut() {
            v.first_edge = len;
            len = len.checked_add(v.num_edges).unwrap_or_else(|| fatal!("too many ICF edges"));
        }

        // Split the array at vertex boundaries so each task can write
        // its own edges independently, even in a single large LTO object.
        let mut edges = vec![0; len as usize];
        rayon::iter::split((vertices, edges.as_mut_slice()), |(group, out)| {
            if group.len() <= 1 {
                return ((group, out), None);
            }
            let (a, b) = group.split_at_mut(group.len() / 2);
            let (left, right) = out.split_at_mut((b[0].first_edge - a[0].first_edge) as usize);
            ((a, left), Some((b, right)))
        })
        .for_each(|(group, mut out)| {
            for v in group {
                let slots = out.split_off_mut(..v.num_edges as usize).unwrap();
                self.compute_digest(ctx, v, slots);
            }
        });
        self.edges = edges;
    }

    // Hash the fixed parts of the section and collect its edges in
    // the same pass so we look up each relocation target only once.
    fn compute_digest<E: Target>(&self, ctx: &Context<E>, v: &mut Vertex, edges: &mut [u32]) {
        let sec = ctx.section(v.id);
        let mut h = DefaultHasher::new();
        sec.name.hash(&mut h);
        flags(sec).hash(&mut h);
        xxh3_64(sec.data).hash(&mut h);

        let mut n = 0;
        for r in relocations(ctx, v.id, |to| {
            edges[n] = self.index(to);
            n += 1;
        }) {
            r.hash(&mut h);
        }

        // A function depends on its unwind information even though
        // the relocations point the other way. Compare associated
        // sections in name order, ignoring debug metadata.
        let file = &ctx.files[v.id.file.index()];
        let offset = self.base[v.id.file.index()];
        let begin = n;
        for child in file.children(sec) {
            let s = &file.sections[child as usize];
            if s.is_output() && !s.name.starts_with(b".debug") {
                edges[n] = offset + child;
                n += 1;
            }
        }
        edges[begin..n].sort_unstable_by_key(|&i| (file.sections[(i - offset) as usize].name, i));
        v.num_edges = n as u32;
        v.key = h.finish();
        self.publish(v);
    }

    fn targets(&self, v: &Vertex) -> impl Iterator<Item = u64> {
        let edges = &self.edges[v.first_edge as usize..][..v.num_edges as usize];
        edges.iter().map(|&i| self.classes[i as usize].load(Relaxed))
    }

    // Each vertex has one writer. Rayon joins the tasks before anyone
    // reads the new partition, so a round never sees a partial update.
    fn publish(&self, v: &Vertex) {
        self.classes[self.index(v.id) as usize].store(v.key, Relaxed);
    }

    fn propagate(&self, vertices: &mut [Vertex]) {
        vertices.par_iter_mut().for_each(|v| {
            let mut hash = v.key;
            for target in self.targets(v) {
                hash = hash.rotate_left(13).wrapping_add(target);
            }
            v.key = hash;
        });
        vertices.par_iter().for_each(|v| self.publish(v));
    }

    fn partition<E: Target>(&self, ctx: &Context<E>, vertices: &mut [Vertex]) {
        let _t = ctx.timer("propagate");

        // Most .pdata records look identical until we account for the
        // function and the targets of that function's relocations.
        self.propagate(vertices);
        self.propagate(vertices);

        // Equal hashes need not mean identical sections. Compare
        // everything except target identities here. The next pass
        // checks those using unique class IDs instead of hashes.
        vertices.par_sort_unstable_by_key(|v| v.key);
        vertices.par_chunk_by_mut(same_class).for_each(|group| {
            split(group, true, |a, b| {
                compare_static(ctx, a.id, b.id).then_with(|| self.targets(a).cmp(self.targets(b)))
            });
        });
        vertices.par_iter().for_each(|v| self.publish(v));

        // Singletons and classes without outgoing edges can never split.
        let mut active: Vec<_> = vertices
            .par_chunk_by_mut(same_class)
            .filter(|g| g.len() > 1 && g[0].num_edges != 0)
            .collect();
        loop {
            let changed = active
                .par_iter_mut()
                .map(|group| split(group, false, |a, b| self.targets(a).cmp(self.targets(b))))
                .reduce(|| false, |a, b| a || b);
            if !changed {
                return;
            }
            active = active
                .into_par_iter()
                .flat_map_iter(|group| {
                    for v in group.iter() {
                        self.publish(v);
                    }
                    group.chunk_by_mut(same_class).filter(|g| g.len() > 1)
                })
                .collect();
        }
    }
}

fn same_class(a: &Vertex, b: &Vertex) -> bool {
    a.key == b.key
}

fn elect(group: &mut [Vertex]) {
    let leader = group.iter().map(|v| v.id).min().unwrap();
    for v in group {
        v.key = encode(leader);
    }
}

// Most groups stay together. Check against a single representative
// first to avoid sorting large groups of identical sections. A group
// that stays together keeps its representative after the first round.
fn split(
    group: &mut [Vertex],
    initial: bool,
    compare: impl Fn(&Vertex, &Vertex) -> Ordering + Sync,
) -> bool {
    if group[1..].iter().all(|v| compare(&group[0], v).is_eq()) {
        if initial {
            elect(group);
        }
        return false;
    }
    group.par_sort_unstable_by(&compare);
    for part in group.chunk_by_mut(|a, b| compare(a, b).is_eq()) {
        elect(part);
    }
    true
}

pub fn fold_identical_sections<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("icf");
    let mut graph = Graph::new(ctx);
    let mut vertices = graph.gather_sections(ctx);
    if vertices.len() < 2 {
        return;
    }
    graph.gather_edges(ctx, &mut vertices);
    graph.partition(ctx, &mut vertices);

    // Alignment is normally the same for all sections in a class.
    // Collect only the few leaders that require an update.
    let updates: Vec<_> = vertices
        .par_chunk_by(same_class)
        .filter(|g| g.len() > 1)
        .filter_map(|g| {
            let leader = decode(g[0].key);
            let max = g.iter().map(|v| ctx.section(v.id).align).max().unwrap();
            (max > ctx.section(leader).align).then_some((leader, max))
        })
        .collect();
    for (id, align) in updates {
        ctx.section_mut(id).align = align;
    }

    let folded: usize = ctx
        .files
        .par_iter_mut()
        .enumerate()
        .map(|(i, file)| {
            let mut n = 0;
            for (j, sec) in file.sections.iter_mut().enumerate() {
                let class = &graph.classes[graph.base[i] as usize + j];
                let leader = decode(class.load(Relaxed));
                if leader != SectionId::new(FileId(i as u32), j) {
                    sec.replacement = Some(leader);
                    n += 1;
                }
            }
            n
        })
        .sum();
    if ctx.args.verbose {
        notice!("mold: folded {folded} of {} eligible COMDAT sections", vertices.len());
    }
}

#[cfg(test)]
mod tests {
    use mold_common::mem::leak_bytes;

    use super::*;
    use crate::arch::X86_64;
    use crate::chunks::output_section::{CODE, DATA, RDATA};
    use crate::input_files::{Input, InputFile};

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
            ctx.files.push(f);
        }
        ctx.files[1].sections[0].align = 64;
        ctx.files[1].sections[3].data = &[1; 12];
        ctx.files[2].sections[2].data = &[2; 12];
        fold_identical_sections(&mut ctx);
        assert_eq!(ctx.section(first(0)).align, 64);
        for i in 0..3 {
            let s = &ctx.files[1].sections[i];
            assert!(s.is_live() && !s.is_output());
            assert_eq!(s.replacement, Some(first(i)));
            assert!(ctx.section(first(i)).is_output());
            assert!(ctx.files[2].sections[i].is_output());
        }
    }

    #[test]
    fn refine_cycles_until_stable() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        // Each file forms a cycle. A single differing addend on the
        // last section must propagate all the way around it.
        let edges: Vec<_> = (0..12).map(|i| [(i + 1) % 12]).collect();
        let parts: Vec<_> = edges.iter().map(|e| (b".text".as_slice(), e.as_slice())).collect();
        for _ in 0..3 {
            ctx.files.push(object(&parts));
        }
        ctx.files[0].sections[11].data = &[1; 12];
        ctx.files[1].sections[11].data = &[1; 12];
        ctx.files[2].sections[11].data = &[2; 12];
        fold_identical_sections(&mut ctx);
        for i in 0..12 {
            assert!(ctx.section(first(i)).is_output());
            assert_eq!(ctx.files[1].sections[i].replacement, Some(first(i)));
            assert!(ctx.files[2].sections[i].is_output());
        }
    }

    #[test]
    fn relocation_targets() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        ctx.files.push(object(&[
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
        fold_identical_sections(&mut ctx);
        assert_eq!(ctx.section(first(2)).replacement, Some(first(1)));
        assert_eq!(ctx.section(first(6)).replacement, Some(first(4)));
        for i in [0, 1, 3, 4, 5, 7, 8, 9] {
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
        ctx.files.push(f);
        ctx.files.push(object(&[(b".rdata", &[])]));
        let exported = ctx.symbols.intern(b"exported");
        ctx.symbols[exported].origin = Origin::Section(first(3), 0);
        ctx.roots.push(exported);
        ctx.args.directives.merges.push((".text".into(), ".custom".into()));
        ctx.args.directives.section_flags.push((".custom".into(), IMAGE_SCN_MEM_WRITE));
        fold_identical_sections(&mut ctx);
        assert_eq!(ctx.section(first(1)).replacement, Some(first(0)));
        for i in 2..10 {
            assert!(ctx.section(first(i)).is_output());
        }
        assert!(ctx.files[1].sections[0].is_output());
    }

    #[test]
    fn hash_collisions() {
        let mut ctx = Context::<X86_64>::new(Default::default());
        ctx.files.push(object(&[
            (b".text", &[2]),
            (b".text", &[3]),
            (b".text", &[]),
            (b".text", &[]),
            (b".text", &[3]),
        ]));
        ctx.files[0].sections[3].data = &[1; 12];
        let mut graph = Graph::new(&ctx);
        let mut vertices = graph.gather_sections(&ctx);
        graph.gather_edges(&ctx, &mut vertices);
        // Force even the propagated hashes to collide. The exact
        // comparison must still find both distinct leaves and callers.
        for v in &mut vertices {
            v.key = 0;
            graph.publish(v);
        }
        graph.partition(&ctx, &mut vertices);
        for (i, &leader) in [0, 1, 2, 3, 1].iter().enumerate() {
            assert_eq!(decode(graph.classes[i].load(Relaxed)), first(leader));
        }
    }

    #[test]
    fn addrsig_uleb() {
        assert_eq!(read_index(&mut &[0x80, 1][..]), Some(128));
        assert_eq!(read_index(&mut &[0xff, 0xff, 0xff, 0xff, 15][..]), Some(u32::MAX));
        assert_eq!(read_index(&mut &[0xff, 0xff, 0xff, 0xff, 16][..]), None);
        assert_eq!(read_index(&mut &[0x80][..]), None);
    }
}
