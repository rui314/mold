//! Merged sections: constant pools such as string literals, deduplicated
//! across all input files.
//!
//! Fragments are deduplicated through a concurrent hash table sized for
//! 2/3 occupancy from an estimate of their number. Most sections follow
//! the deterministic bucket order of [`FrozenMap::sorted_entries`]. For
//! compressed debug sections we use lexicographic order.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::sync::RwLock;
use std::sync::atomic::Ordering;

use bstr::BStr;
use mold_common::bits::align_to;
use mold_common::concurrent_map::{ConcurrentMap, EntryId, FrozenMap, NUM_SHARDS};
use mold_common::hyperloglog::HyperLogLog;
use mold_common::out;
use mold_common::output_file::split_at_offsets;
use mold_common::perf::Timers;
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::ChunkHeader;
use crate::cmdline::{Args, DebugCompression};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::display_file;
use crate::input_sections::{MergeInfo, SectionFragment, SectionRef};

/// Index of a merged section in `Context::merged_sections`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MergedSectionId(pub u32);

impl MergedSectionId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// A conversion worker's bounded cache. Keys are copied because the shared
/// section vector can move as other workers add sections; IDs remain stable.
#[derive(Default)]
pub struct MergedSectionCache {
    entries: Vec<(MergedSectionKey<'static>, MergedSectionId)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MergedSectionKey<'a> {
    name: &'a BStr,
    flags: u64,
    sh_type: u32,
    entsize: u64,
}

// MergedSection represents an output section containing a constant pool such
// as string literals or floating-point constants.
#[derive(Debug)]
pub struct MergedSection<E: Target> {
    pub hdr: ChunkHeader<E>,

    /// The input sections merged into this one.
    pub members: Vec<SectionRef>,

    /// The fragment map while fragments are being inserted.
    pub map: ConcurrentMap<SectionFragment>,

    /// The fragments once insertion is done.
    pub fragments: FrozenMap<SectionFragment>,
    pub estimation: u64,
    pub resolved: bool,

    /// Each output shard covers one hash-table shard or one range of strings.
    shards: Vec<Vec<EntryId>>,

    /// The start offsets of the 32-bit and unrestricted halves of every
    /// shard, followed by the section size.
    shard_offsets: Vec<u64>,
}

/// A direct reference to one input member while allocated merged sections
/// are resolved in parallel. C++ mold keeps the same pointers in
/// `MergedSection::members`; Rust keeps the durable section references there
/// and borrows the stable objects directly for this phase.
pub struct ResolveMember<'a> {
    pub merge_info: &'a mut MergeInfo,
    pub data: &'static [u8],
    pub filename: &'a str,
    pub archive_name: &'a std::path::Path,
    pub name: &'static BStr,
}

#[derive(Clone, Copy)]
pub struct ResolveOptions<'a> {
    pub allocated_only: bool,
    pub args: &'a Args,
    pub comment: Option<MergedSectionId>,
    pub cmdline_args: &'a [Cow<'static, OsStr>],
    pub timers: &'a Timers,
}

fn merged_output_name(
    args: &Args,
    name: &'static BStr,
    flags: u64,
    entsize: u64,
    addralign: u64,
) -> Cow<'static, [u8]> {
    if args.relocatable && !args.relocatable_merge_sections {
        return Cow::Borrowed(name);
    }
    if !args.unique.is_empty() && args.unique.find(name) != -1 {
        return Cow::Borrowed(name);
    }

    // GCC seems to create sections named ".rodata.strN.<mangled-symbol-name>.M"
    // or ".rodata.cst.<mangled-symbol-name>.cstN". We want to eliminate the
    // symbol name part from the section name.
    if name.starts_with(b".rodata.") {
        let name2 = if flags & SHF_STRINGS as u64 != 0 {
            format!(".rodata.str{entsize}.{addralign}")
        } else {
            format!(".rodata.cst{entsize}")
        };
        if name == name2.as_bytes() {
            return Cow::Borrowed(name);
        }
        return Cow::Owned(name2.into_bytes());
    }
    Cow::Borrowed(name)
}

impl<E: Target> MergedSection<E> {
    fn new(name: &'static BStr, flags: u64, sh_type: u32, entsize: u64) -> Self {
        let mut hdr = ChunkHeader::<E>::with_name(name, sh_type, flags);
        hdr.shdr.sh_entsize.set(entsize);
        Self {
            hdr,
            members: Vec::new(),
            map: ConcurrentMap::default(),
            fragments: FrozenMap::default(),
            estimation: 0,
            resolved: false,
            shards: Vec::new(),
            shard_offsets: Vec::new(),
        }
    }

    /// Finds or creates the merged section an input section belongs to.
    /// Files are converted in parallel, and nearly every lookup finds an
    /// existing section, so the list is only write-locked to add one.
    pub fn get_instance(
        args: &Args,
        sections: &RwLock<Vec<Self>>,
        name: &'static BStr,
        shdr: &ElfShdr<E>,
        cache: &mut MergedSectionCache,
    ) -> Option<MergedSectionId> {
        let sh_flags = shdr.sh_flags.get();
        if sh_flags & SHF_MERGE as u64 == 0 {
            return None;
        }
        let addralign = shdr.sh_addralign.get().max(1);
        let flags = sh_flags & !(SHF_GROUP as u64) & !(SHF_COMPRESSED as u64);
        let mut entsize = shdr.sh_entsize.get();
        if entsize == 0 {
            entsize = if sh_flags & SHF_STRINGS as u64 != 0 { 1 } else { shdr.sh_addralign.get() };
        }
        if entsize == 0 {
            return None;
        }

        let name = merged_output_name(args, name, flags, entsize, addralign);
        let sh_type = shdr.sh_type.get();
        let key = MergedSectionKey { name: BStr::new(&name), flags, sh_type, entsize };
        if let Some((_, id)) = cache.entries.iter().find(|(k, _)| *k == key) {
            return Some(*id);
        }
        let mut remember = |id, name: &'static BStr| {
            // Bound lookup cost even when --unique creates many sections.
            if cache.entries.len() < 32 {
                let key = MergedSectionKey { name, flags, sh_type, entsize };
                cache.entries.push((key, id));
            }
            Some(id)
        };
        let find = |sections: &[Self]| {
            sections
                .iter()
                .enumerate()
                .find(|(_, s)| {
                    s.hdr.name == name.as_ref()
                        && s.hdr.shdr.sh_flags.get() == flags
                        && s.hdr.shdr.sh_type.get() == sh_type
                        && s.hdr.shdr.sh_entsize.get() == entsize
                })
                .map(|(i, s)| (MergedSectionId(i as u32), s.hdr.name))
        };

        // Search for an existing output section.
        if let Some((id, name)) = find(&sections.read().unwrap()) {
            return remember(id, name);
        }

        // Create a new output section.
        let mut sections = sections.write().unwrap();
        if let Some((id, name)) = find(&sections) {
            return remember(id, name);
        }
        // Only a new section needs to retain its generated name permanently.
        let name = BStr::new(match name {
            Cow::Borrowed(name) => name,
            Cow::Owned(name) => mold_common::mem::leak_bytes(name),
        });
        sections.push(Self::new(name, flags, sh_type, entsize));
        remember(MergedSectionId(sections.len() as u32 - 1), name)
    }

    pub fn insert(
        &self,
        data: &'static [u8],
        hash: u64,
        p2align: u8,
        gc_sections: bool,
    ) -> EntryId {
        // Even if GC is enabled, we garbage-collect only memory-allocated
        // strings. Non-memory-allocated strings are typically identifiers
        // used by debug info. To remove such strings, use the `strip`
        // command.
        let is_alive = !gc_sections || !self.is_alloc();
        let (id, frag, _) = self.map.insert_with(data, hash, || SectionFragment::new(is_alive));
        // Most insertions find the fragment there already, so the alignment
        // is only written when it grows: an atomic update on every insertion
        // would bounce the cache line of a popular fragment between cores.
        if frag.p2align.load(Ordering::Relaxed) < p2align {
            frag.p2align.fetch_max(p2align, Ordering::Relaxed);
        }
        id
    }

    fn finish_resolution(&mut self, args: &Args, p2align: u8) {
        self.hdr.shdr.sh_addralign.set(1 << p2align);
        self.fragments = std::mem::take(&mut self.map).freeze();
        self.resolved = true;

        // Wait until after GC to lay out allocated sections.
        if self.is_alloc() {
            return;
        }

        // Sort merged string sections to improve the compression ratio of
        // debug info. Putting strings with common prefixes next to each
        // other helps zlib and zstd find longer matches.
        if args.compress_debug_sections != DebugCompression::None
            && self.hdr.name.starts_with(b".debug_")
            && self.hdr.shdr.sh_flags.get() & SHF_STRINGS as u64 != 0
        {
            self.shards = sort_by_contents(&self.fragments);
        }
        layout(self);
    }

    pub fn is_alloc(&self) -> bool {
        self.hdr.shdr.sh_flags.get() & SHF_ALLOC as u64 != 0
    }
}

/// Splits the members into fragments and deduplicates them.
pub fn resolve<E: Target>(ctx: &mut Context<E>, id: MergedSectionId) {
    let Context { objs, merged_sections, args, timers, .. } = ctx;
    let msec = &merged_sections[id.index()];
    let gc_sections = args.gc_sections;

    // The members, by file: a file's sections are worked on by one task.
    let mut member_shndx: Vec<Vec<u32>> = vec![Vec::new(); objs.pool_len()];
    for m in &msec.members {
        member_shndx[m.file.index()].push(m.shndx);
    }

    // Split the members into pieces, estimating the number of distinct
    // ones to size the table.
    let t = timers.start("split_contents");
    let estimate = objs
        .par_iter_mut()
        .filter_map(|file| {
            let shndx = &member_shndx[file.id().index()];
            (!shndx.is_empty()).then_some((file, shndx))
        })
        .fold(HyperLogLog::default, |mut sketch, (file, shndx)| {
            let mut slots = std::mem::take(&mut file.sections);
            for &i in shndx {
                let (m, isec) =
                    slots.merge_info_with_section_mut(i as usize).expect("a mergeable section");
                let name = isec.name(file);
                m.split_contents::<E>(file, isec.contents(), name, msec, &mut sketch);
            }
            file.sections = slots;
            sketch
        })
        .reduce(HyperLogLog::default, |a, b| a.merged(&b));
    drop(t);

    // We aim for a 2/3 occupancy ratio
    let t = timers.start("resize");
    let msec = &mut merged_sections[id.index()];
    msec.estimation = estimate.cardinality();
    msec.map = ConcurrentMap::with_capacity(msec.estimation as usize * 3 / 2);
    drop(t);

    let t = timers.start("resolve_contents");
    objs.par_iter_mut()
        .filter_map(|file| {
            let shndx = &member_shndx[file.id().index()];
            (!shndx.is_empty()).then_some((file, shndx))
        })
        .for_each(|(file, shndx)| {
            for &i in shndx {
                let (m, isec) = file
                    .sections
                    .merge_info_with_section_mut(i as usize)
                    .expect("a mergeable section");
                m.resolve_contents(isec.contents(), msec, gc_sections);
            }
        });
    drop(t);

    if ctx.comment == Some(id) {
        add_comment_strings(msec, gc_sections, &ctx.cmdline_args);
    }

    // Compute section alignment
    let p2align = msec
        .members
        .iter()
        .filter_map(|m| objs[m.file.index()].merge_info(m.shndx as usize))
        .map(|m| m.p2align)
        .max()
        .unwrap_or(0);

    msec.finish_resolution(args, p2align);
}

/// Resolves selected merged sections concurrently, as C++ mold does.
/// Direct member borrows let different parent sections mutate disjoint
/// `MergeInfo`s even when they belong to the same object file.
pub fn resolve_sections<E: Target>(
    sections: &mut [MergedSection<E>],
    members: &mut [Vec<ResolveMember<'_>>],
    options: ResolveOptions<'_>,
) {
    let ResolveOptions { allocated_only, args, comment, cmdline_args, timers } = options;
    let gc_sections = args.gc_sections;
    let t = timers.start("split_contents");
    let estimates: Vec<Option<HyperLogLog>> = sections
        .par_iter()
        .zip(members.par_iter_mut())
        .map(|(section, members)| {
            (!section.resolved && (!allocated_only || section.is_alloc())).then(|| {
                members
                    .par_iter_mut()
                    .fold(HyperLogLog::default, |mut sketch, member| {
                        member.merge_info.split_contents::<E>(
                            &display_file(member.filename, member.archive_name),
                            member.data,
                            member.name,
                            section,
                            &mut sketch,
                        );
                        sketch
                    })
                    .reduce(HyperLogLog::default, |a, b| a.merged(&b))
            })
        })
        .collect();
    drop(t);

    // We aim for a 2/3 occupancy ratio
    let t = timers.start("resize");
    sections.par_iter_mut().zip(&estimates).for_each(|(section, estimate)| {
        if let Some(estimate) = estimate {
            section.estimation = estimate.cardinality();
            section.map = ConcurrentMap::with_capacity(section.estimation as usize * 3 / 2);
        }
    });
    drop(t);

    let t = timers.start("resolve_contents");
    sections
        .par_iter()
        .zip(members.par_iter_mut())
        .filter(|(section, _)| !section.resolved && (!allocated_only || section.is_alloc()))
        .for_each(|(section, members)| {
            members.par_iter_mut().for_each(|member| {
                member.merge_info.resolve_contents(member.data, section, gc_sections);
            });
        });
    drop(t);

    sections
        .par_iter_mut()
        .zip(members.par_iter())
        .enumerate()
        .filter(|(_, (section, _))| !section.resolved && (!allocated_only || section.is_alloc()))
        .for_each(|(i, (section, members))| {
            if comment == Some(MergedSectionId(i as u32)) {
                add_comment_strings(section, gc_sections, cmdline_args);
            }

            // Compute section alignment
            let p2align = members.iter().map(|member| member.merge_info.p2align).max().unwrap_or(0);
            section.finish_resolution(args, p2align);
        });
}

// Add strings to .comment
fn add_comment_strings<E: Target>(
    msec: &MergedSection<E>,
    gc_sections: bool,
    cmdline_args: &[Cow<'static, OsStr>],
) {
    let add = |mut bytes: Vec<u8>| {
        bytes.push(0);
        let data = mold_common::mem::leak_bytes(bytes);
        msec.insert(data, xxhash_rust::xxh3::xxh3_64(data), 0, gc_sections);
    };
    // Add an identification string to .comment.
    add(crate::cmdline::VERSION.as_bytes().to_vec());

    // Embed command line arguments for debugging.
    if std::env::var_os("MOLD_DEBUG").is_some_and(|v| !v.is_empty()) {
        let mut bytes = b"mold command line: ".to_vec();
        for (i, arg) in cmdline_args[1..].iter().enumerate() {
            if i != 0 {
                bytes.push(b' ');
            }
            bytes.extend_from_slice(arg.as_encoded_bytes());
        }
        add(bytes);
    }
}

/// Lays out the live fragments and computes the section size.
pub fn compute_section_size<E: Target>(ctx: &mut Context<E>, id: MergedSectionId) {
    if !ctx.merged_sections[id.index()].resolved {
        resolve(ctx, id);
    }
    if ctx.merged_sections[id.index()].is_alloc() {
        layout(&mut ctx.merged_sections[id.index()]);
    }
}

// Sort fragments lexicographically across all shards.
fn sort_by_contents(frags: &FrozenMap<SectionFragment>) -> Vec<Vec<EntryId>> {
    let mut shards: Vec<_> =
        (0..NUM_SHARDS).into_par_iter().map(|i| frags.sorted_entries(i)).collect();

    // Parallel sample sort. Hashing scatters similar strings across shards,
    // so we can sample just the first shard to divide the strings into
    // roughly equal ranges in lexicographic order.
    const SAMPLES_PER_RANGE: usize = 32;
    let key = |&id: &EntryId| frags.key(id);
    let mut sample: Vec<_> =
        shards[0].iter().take(SAMPLES_PER_RANGE * NUM_SHARDS).map(key).collect();
    sample.sort_unstable();
    let splitters: Vec<_> = sample.into_iter().step_by(SAMPLES_PER_RANGE).skip(1).collect();

    // Give each input shard its own bucket for each range to avoid locking.
    let buckets: Vec<_> = shards
        .par_iter()
        .map(|shard| {
            let mut buckets = vec![Vec::new(); NUM_SHARDS];
            for &id in shard {
                let s = frags.key(id);
                buckets[splitters.partition_point(|&p| p <= s)].push(id);
            }
            buckets
        })
        .collect();

    // Gather the i-th bucket from every input shard into output shard i.
    // The ranges are already in order, so no merge is needed after sorting.
    shards.par_iter_mut().enumerate().for_each(|(i, shard)| {
        shard.clear();
        for b in &buckets {
            shard.extend_from_slice(&b[i]);
        }
        shard.sort_by_cached_key(key);
    });
    shards
}

/// Lays out one resolved merged section. Different merged sections have no
/// shared mutable state, so callers can run this for all of them in parallel.
pub fn layout<E: Target>(msec: &mut MergedSection<E>) {
    debug_assert!(msec.resolved);
    let frags = &msec.fragments;

    // If we don't have an order yet, enumerate each shard as we lay
    // it out to avoid a separate parallel pass over the shards.
    let shards = &mut msec.shards;
    let needs_init = shards.is_empty();
    if needs_init {
        shards.resize_with(NUM_SHARDS, Vec::new);
    }

    // Within a shard, fragments that must be reachable with 32-bit
    // relocations come first; the 32-bit halves of all shards precede the
    // other halves.
    let (near, far): (Vec<_>, Vec<_>) = shards
        .par_iter_mut()
        .enumerate()
        .map(|(i, fragments)| {
            if needs_init {
                *fragments = frags.sorted_entries(i);
            }

            let mut near_size = 0;
            let mut far_size = 0;
            for &entry in fragments.iter() {
                let frag = frags.get(entry);
                if !frag.is_alive() {
                    continue;
                }
                if frag.is_32bit() {
                    near_size = align_to(near_size, 1 << frag.p2align.load(Ordering::Relaxed));
                    frag.set_offset(near_size);
                    near_size += frags.key(entry).len() as u64;
                } else {
                    far_size = align_to(far_size, 1 << frag.p2align.load(Ordering::Relaxed));
                    frag.set_offset(far_size);
                    far_size += frags.key(entry).len() as u64;
                }
            }
            (near_size, far_size)
        })
        .unzip();

    let addralign = msec.hdr.shdr.sh_addralign.get();
    let mut shard_offsets = Vec::with_capacity(NUM_SHARDS * 2 + 1);
    shard_offsets.push(0);
    for size in near.into_iter().chain(far) {
        shard_offsets.push(align_to(shard_offsets.last().copied().unwrap() + size, addralign));
    }

    shards.par_iter().enumerate().for_each(|(i, shard)| {
        for &entry in shard {
            let frag = frags.get(entry);
            if frag.is_alive() {
                let base =
                    if frag.is_32bit() { shard_offsets[i] } else { shard_offsets[i + NUM_SHARDS] };
                frag.set_offset(frag.offset() + base);
            }
        }
    });

    let size = shard_offsets.last().copied().unwrap();
    msec.hdr.shdr.sh_size.set(size);
    msec.shard_offsets = shard_offsets;
}

pub fn write_to<E: Target>(ctx: &Context<E>, id: MergedSectionId, buf: &mut [u8]) {
    let msec = &ctx.merged_sections[id.index()];
    let frags = &msec.fragments;

    // There might be gaps between strings to satisfy alignment requirements.
    // If that's the case, we need to zero-clear them.
    let has_gaps = msec.hdr.shdr.sh_addralign.get() > 1
        && msec.hdr.shdr.sh_addralign.get() != msec.hdr.shdr.sh_entsize.get();

    // Layout gave each shard one region for its 32-bit fragments and one
    // for the rest, so each shard writes only its two regions.
    let offsets = &msec.shard_offsets;
    let mut regions = split_at_offsets(buf, &offsets[..NUM_SHARDS * 2]);
    let (near, far) = regions.split_at_mut(NUM_SHARDS);
    msec.shards.par_iter().enumerate().zip(near).zip(far).for_each(|(((i, shard), near), far)| {
        if has_gaps {
            near.fill(0);
            far.fill(0);
        }
        for &entry in shard {
            let frag = frags.get(entry);
            if frag.is_alive() {
                let key = frags.key(entry);
                let (region, base) = if frag.is_32bit() {
                    (&mut **near, offsets[i])
                } else {
                    (&mut **far, offsets[i + NUM_SHARDS])
                };
                let start = (frag.offset() - base) as usize;
                region[start..start + key.len()].copy_from_slice(key);
            }
        }
    });
}

pub fn print_stats<E: Target>(msec: &MergedSection<E>) {
    out!("{} estimation={} actual={}", msec.hdr.name, msec.estimation, msec.fragments.len());
}
