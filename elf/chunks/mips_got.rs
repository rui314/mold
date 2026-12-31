//! `.got`, the primary and secondary global offset tables of a MIPS file.
//!
//! MIPS code typically loads an address from the GOT with a single
//! instruction such as `lw $t9, offset($gp)`. The offset is a signed
//! 16-bit immediate, so one value of `$gp` can reach only 64 KiB of data.
//! Code compiled with `-mxgot` can use a longer sequence for some accesses,
//! but even that code needs short offsets for TLS.
//!
//! If the GOT grows too large, we give different input files different
//! values of `$gp`. Each group of files shares a GOT, with `$gp` set to
//! its start plus 0x7ff0. A symbol used by two groups may have an entry
//! in each. That's why the file containing the reference determines which
//! entry to use. All the GOTs occupy one contiguous output section.
//!
//! The dynamic linker knows about just one GOT, called the primary GOT.
//! It finds it via `DT_PLTGOT` and relocates it without a relocation
//! record for each entry. The usual layout of the first group is
//!
//! ```text
//!     [reserved][local entries][global entries][TLS, etc.][long offsets]
//!     |<----------- primary GOT ------------->|
//! ```
//!
//! The first `DT_MIPS_LOCAL_GOTNO` words include two reserved words.
//! The loader skips those two and adds the load bias to each local entry.
//! The global entries correspond one-to-one to the symbols starting at
//! `DT_MIPS_GOTSYM` in `.dynsym`. We put the globals accessed with short
//! offsets from the first `$gp` at the front of this list. The rest can
//! extend beyond the reach of `$gp`. If that puts TLS out of reach, we
//! move TLS and other private entries in front of the primary GOT.
//!
//! The first group uses the primary entries directly. For entries outside
//! the primary GOT, including all secondary GOTs, we emit explicit dynamic
//! relocations as needed. For example, a secondary entry for an imported
//! function gets an `R_MIPS_REL32` referencing the same dynamic symbol.
//!
//! We build the GOT in three steps.
//!
//! 1. `compute_section_size` collects the entries needed by each file,
//!    groups files that can share a `$gp` and assigns space to each group.
//! 2. `sort_dynsyms` gives the global entries their final order once we
//!    know which of them the first group needs within reach of `$gp`.
//! 3. `finalize_pagerefs` fills the reserved GOT_PAGE slots once we know
//!    the addresses of the output sections.

use std::ops::Range;

use hashbrown::{HashMap, HashSet};
use mold_common::fatal;
use mold_common::parallel::stable_partition;
use rayon::prelude::*;

use crate::arch::{Target, mips};
use crate::chunks::output_section::AbsRelKind;
use crate::chunks::{ChunkHeader, ChunkId};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::{FileId, SymtabBlock};
use crate::input_sections::InputSection;
use crate::symbol::SymbolId;

pub const GP_OFFSET: i64 = 0x7ff0;
const RESERVED: usize = 2;

// A signed 16-bit displacement reaches 16 bytes before the start of
// the group. That leaves 0xfff0 bytes for entries in the group itself.
fn capacity<E: Target>() -> usize {
    (GP_OFFSET as usize + 0x8000) / E::WORD_SIZE
}

// What a GOT reference needs to load. Addr and PageRef include the addend
// because references to foo and foo+4 can need different entries. Two
// PageRefs can share a slot if both need the same rounded address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GotKey {
    Addr(SymbolId, i64),
    PageRef(SymbolId, i64),
    TlsGd(SymbolId),
    TlsLd,
    GotTp(SymbolId),
}

impl GotKey {
    fn words(self) -> usize {
        // General and local dynamic TLS use a pair of words for the
        // module ID and the offset within that module's TLS block.
        if matches!(self, Self::TlsGd(_) | Self::TlsLd) { 2 } else { 1 }
    }

    fn class<E: Target>(self, ctx: &Context<E>) -> Class {
        match self {
            Self::Addr(id, a) if mips::is_dynamic(&ctx.symbols[id]) => {
                if a == 0 {
                    Class::Global
                } else {
                    Class::Private
                }
            }
            Self::Addr(id, _) | Self::PageRef(id, _)
                if !ctx.args.pic || ctx.symbols[id].is_relative() =>
            {
                Class::Local
            }
            _ => Class::Private,
        }
    }

    // A versioned symbol and its alias can share a .dynsym index.
    // Use the same key for both so we allocate only one global entry.
    fn canonical<E: Target>(self, ctx: &Context<E>) -> Self {
        if let Self::Addr(id, a) = self
            && ctx.symbols[id].shares_dynsym()
        {
            return Self::Addr(ctx.mips_got.as_ref().unwrap().aliases[&id], a);
        }
        self
    }
}

// How the loader relocates entries in the first group. It adds the
// load bias to Local entries and looks up Global entries by name.
// Private entries, such as TLS pairs and imported addresses with a
// nonzero addend, need space outside both arrays. We emit explicit
// relocations for them and for all secondary GOTs as needed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Local,
    Global,
    Private,
}

// A PageRef requests the rounded address loaded by GOT_PAGE or a
// local GOT16 on O32. A second instruction adds a signed 16-bit
// immediate supplied by GOT_OFST or LO16, respectively.
// For example, 0x17fff needs 0x10000 in the GOT, while the next byte
// needs 0x20000 with an offset of -0x8000.
fn pageref_value<E: Target>(addr: u64) -> u64 {
    let value = addr.wrapping_add(0x8000) & !0xffff;
    if E::IS_64 { value } else { value as u32 as u64 }
}

// The set of GOT entries needed by one input file or a group of files.
// We collect these in parallel for each file, then merge in input order.
#[derive(Default)]
struct Requests {
    // Keep the keys in first-use order so the layout is reproducible.
    keys: Vec<GotKey>,
    // Each key occurs once. A single short reference forces the entry
    // within reach of $gp even if all other references use -mxgot.
    short: HashMap<GotKey, bool>,
    // Count distinct (output section, 64 KiB interval) pairs to bound
    // the number of slots we need for GOT_PAGE references.
    pageref_candidates: HashSet<(ChunkId, i64)>,
    // Keep the target offset of each reference within its output section
    // so we can compute the actual GOT values after layout.
    pageref_offsets: Vec<(ChunkId, i64)>,
}

impl Requests {
    fn add(&mut self, key: GotKey, short: bool) {
        self.short.entry(key).and_modify(|v| *v |= short).or_insert_with(|| {
            self.keys.push(key);
            short
        });
    }

    // We need the size of .got to lay out the output sections, but we need
    // their addresses to tell which references can share a GOT entry. For
    // example, .data and .data+4 need one entry if .data starts at 0x10000
    // and two if it starts at 0x17ffc.
    //
    // Split each output section into 64 KiB intervals. For a reference
    // into interval i, the rounded address is either i or i+1 steps of
    // 64 KiB from the rounded section base. Reserve space for both
    // possibilities. Adjacent intervals share a candidate, so k consecutive
    // intervals need only k+1 slots.
    //
    // Return false for symbols without a fixed position within an
    // output section. Give those a slot of their own.
    fn add_pageref<E: Target>(&mut self, ctx: &Context<E>, id: SymbolId, addend: i64) -> bool {
        let sym = &ctx.symbols[id];
        let (section, offset) = if let Some(frag) = sym.fragment() {
            (ChunkId::Merged(frag.section), ctx.fragment(frag).offset())
        } else if let Some(isec) = sym.input_section_ref(ctx) {
            let isec = isec.icf_leader().map_or(isec, |leader| ctx.section(leader));
            let Some(osec) = isec.output_section else { return false };
            (ChunkId::Output(osec), isec.offset())
        } else {
            return false;
        };
        let offset = offset.wrapping_add(sym.value).wrapping_add_signed(addend) as i64;
        let i = offset >> 16;
        self.pageref_candidates.insert((section, i));
        self.pageref_candidates.insert((section, i + 1));
        self.pageref_offsets.push((section, offset));
        true
    }

    fn scan<E: Target>(&mut self, ctx: &Context<E>, isec: &InputSection<E>) {
        let file = &ctx.objs[isec.file.index()];
        let rels = isec.rels(file);
        for i in 0..rels.len() {
            let Some((key, short)) = mips::got_key(ctx, isec, &rels[i..]) else { continue };
            if let GotKey::PageRef(id, a) = key
                && self.add_pageref(ctx, id, a)
            {
                continue;
            }
            self.add(key.canonical(ctx), short);
        }
    }
}

// Number of words that short references in this group need. We can
// place entries used only by long references beyond the 16-bit limit.
// The GOT_PAGE slot count is an upper bound until we know the addresses.
#[derive(Clone, Copy, Default)]
struct Size {
    local: usize,
    pageref_words: usize,
    global: usize,
    private: usize,
}

impl Size {
    // The primary GOT must have room for all globals, even those
    // referenced only from secondary GOTs. If the full array pushes
    // private entries out of reach, move them to the front of the group.
    //
    //   [zero][private][reserved][locals][GOT_PAGE][globals][long]
    //   ^              ^
    //   $gp - 0x7ff0   DT_PLTGOT
    //
    // glibc's loader writes to $gp-0x7ff0 during its own startup.
    // Normally the first reserved word is already there.
    fn prefix<E: Target>(self, globals: usize) -> usize {
        let end = RESERVED + self.local + self.pageref_words + globals + self.private;
        if self.private != 0 && end > capacity::<E>() { 1 + self.private } else { 0 }
    }

    fn fits<E: Target>(self, primary: bool, globals: usize) -> bool {
        let n = self.local + self.pageref_words + self.global;
        if primary {
            // Only the first self.global entries of the global array
            // need short offsets. If private entries follow the array,
            // prefix() has already checked that they fit there.
            self.prefix::<E>(globals) + RESERVED + n <= capacity::<E>()
        } else {
            n + self.private <= capacity::<E>()
        }
    }
}

// One tentative GOT. Delay assigning slots until all files have been
// grouped, since adding a file can change which entries need short offsets.
#[derive(Default)]
struct Builder {
    requests: Requests,
    size: Size,
}

impl Builder {
    // Try adding a whole input without changing the group on failure.
    // Accept the first input of a new secondary GOT unconditionally.
    // We may have reserved too many slots for GOT_PAGE references.
    // Defer the overflow check until finalize_pagerefs knows how many
    // slots the input actually needs.
    fn merge<E: Target>(
        &mut self,
        ctx: &Context<E>,
        input: &Requests,
        primary: bool,
        globals: usize,
        force: bool,
    ) -> bool {
        let req = &mut self.requests;
        let mut size = self.size;
        for &key in &input.keys {
            // Count a key the first time a short reference needs it,
            // even if an earlier long reference already requested it.
            if !input.short[&key] || req.short.get(&key) == Some(&true) {
                continue;
            }
            match key.class(ctx) {
                Class::Local => size.local += 1,
                Class::Global => size.global += 1,
                Class::Private => size.private += key.words(),
            }
        }
        size.pageref_words += input.pageref_candidates.difference(&req.pageref_candidates).count();
        if !force && !size.fits::<E>(primary, globals) {
            return false;
        }
        for &key in &input.keys {
            req.add(key, input.short[&key]);
        }
        req.pageref_candidates.extend(&input.pageref_candidates);
        req.pageref_offsets.extend_from_slice(&input.pageref_offsets);
        self.size = size;
        true
    }
}

// One group's part of .got. When applying a relocation we select the
// group by the referring section, then look up the key within that group.
// The same key in a different group can have a different displacement.
#[derive(Debug, Default)]
pub(crate) struct GotGroup {
    // All indices are in words. Only start is relative to .got.
    start: usize,
    indices: HashMap<GotKey, usize>,
    // Range of GOT slots reserved for GOT_PAGE references in this group.
    pageref_slots: Range<usize>,
    // After layout, finalize_pagerefs converts the section offsets into
    // a map from each distinct rounded address to its GOT slot index.
    pageref_offsets: Vec<(ChunkId, i64)>,
    pageref_indices: HashMap<u64, usize>,
}

impl GotGroup {
    pub fn gp<E: Target>(&self, ctx: &Context<E>) -> u64 {
        gp(ctx) + (self.start * E::WORD_SIZE) as u64
    }

    pub fn entry_addr<E: Target>(&self, ctx: &Context<E>, key: GotKey) -> u64 {
        self.gp(ctx).wrapping_add_signed(self.disp(ctx, key))
    }

    pub fn disp<E: Target>(&self, ctx: &Context<E>, key: GotKey) -> i64 {
        let idx = if let GotKey::PageRef(id, a) = key {
            // Absolute symbols must not share a slot subject to a base
            // relocation, even if the rounded addresses happen to match.
            *self.indices.get(&key).unwrap_or_else(|| {
                let addr = ctx.symbols[id].addr(ctx).wrapping_add_signed(a);
                &self.pageref_indices[&pageref_value::<E>(addr)]
            })
        } else {
            self.indices[&key.canonical(ctx)]
        };
        (idx * E::WORD_SIZE) as i64 - GP_OFFSET
    }
}

// The initial contents of one word of .got. A two-word TLS entry has
// two slots but only one GotKey, which points to the first slot.
#[derive(Clone, Copy, Debug)]
enum Slot {
    Constant(u64),
    DtpOffset(SymbolId),
    Global(SymbolId),
    Entry(GotKey),
}

// An explicit dynamic relocation. Keep the byte offset within .got and
// the symbol ID until the section address and .dynsym indices are known.
#[derive(Debug)]
struct DynRel {
    offset: u64,
    ty: u32,
    sym: Option<SymbolId>,
}

// All groups share one output section. The slots give copy_buf the
// contents in file order. The groups provide the reverse lookup from
// a reference in an input file to the slot that satisfies it.
#[derive(Debug)]
pub struct MipsGotSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    // Byte offset of the primary GOT from the start of .got.
    pub primary_offset: u64,
    pub local_gotno: u64,
    pub num_globals: u64,
    pub has_gottp: bool,
    // The bool marks globals that the first group needs to reach
    // with a short instruction.
    globals: HashMap<SymbolId, bool>,
    aliases: HashMap<SymbolId, SymbolId>,
    groups: Vec<GotGroup>,
    // Indexed by ObjId. All fragments of .init form one function and
    // must agree on $gp across files. The same applies to .fini.
    file_groups: Vec<u32>,
    init_group: u32,
    fini_group: u32,
    slots: Vec<Slot>,
    rels: Vec<DynRel>,
}

pub fn new<E: Target>() -> MipsGotSection<E> {
    let flags = SHF_ALLOC | SHF_WRITE | SHF_MIPS_GPREL;
    let mut hdr = ChunkHeader::<E>::new(".got", SHT_PROGBITS, flags as u64);
    hdr.shdr.sh_addralign.set(E::WORD_SIZE as u64);
    hdr.shdr.sh_entsize.set(E::WORD_SIZE as u64);
    hdr.is_relro = true;
    MipsGotSection {
        hdr,
        primary_offset: 0,
        local_gotno: 0,
        num_globals: 0,
        has_gottp: false,
        globals: HashMap::new(),
        aliases: HashMap::new(),
        groups: Vec::new(),
        file_groups: Vec::new(),
        init_group: 0,
        fini_group: 0,
        slots: Vec::new(),
        rels: Vec::new(),
    }
}

pub fn gp<E: Target>(ctx: &Context<E>) -> u64 {
    ctx.mips_got.as_ref().unwrap().hdr.shdr.sh_addr.get() + GP_OFFSET as u64
}

impl<E: Target> MipsGotSection<E> {
    pub(crate) fn for_section(&self, ctx: &Context<E>, isec: &InputSection<E>) -> &GotGroup {
        let idx = match section_name(ctx, isec) {
            b".init" => self.init_group,
            b".fini" => self.fini_group,
            _ => self.file_groups[isec.file.index()],
        };
        &self.groups[idx as usize]
    }

    fn add_rel(&mut self, idx: usize, ty: u32, sym: Option<SymbolId>) {
        self.rels.push(DynRel { offset: (idx * E::WORD_SIZE) as u64, ty, sym });
    }

    // The loader relocates the local entries of the primary GOT
    // implicitly using DT_MIPS_LOCAL_GOTNO. For other entries we
    // decide here which dynamic relocations to emit.
    fn add_entry(&mut self, ctx: &Context<E>, group: &mut GotGroup, key: GotKey, implicit: bool) {
        let i = self.slots.len();
        group.indices.insert(key, i - group.start);
        self.slots.push(Slot::Entry(key));
        if key.words() == 2 {
            self.slots.push(match key {
                GotKey::TlsGd(id) if !ctx.symbols[id].is_imported() => Slot::DtpOffset(id),
                _ => Slot::Constant(0),
            });
        }
        if implicit {
            return;
        }
        match key {
            GotKey::Addr(id, _) if mips::is_dynamic(&ctx.symbols[id]) => {
                self.add_rel(i, E::R_DYN_ABS, Some(id));
            }
            GotKey::Addr(id, _) | GotKey::PageRef(id, _) => {
                if ctx.args.pic && ctx.symbols[id].is_relative() {
                    self.add_rel(i, E::R_RELATIVE, None);
                }
            }
            GotKey::TlsGd(id) if ctx.symbols[id].is_imported() => {
                self.add_rel(i, E::R_DTPMOD, Some(id));
                self.add_rel(i + 1, E::R_DTPOFF, Some(id));
            }
            GotKey::TlsGd(_) | GotKey::TlsLd => {
                if ctx.args.shared {
                    self.add_rel(i, E::R_DTPMOD, None);
                }
            }
            GotKey::GotTp(id) => {
                self.has_gottp = true;
                if ctx.symbols[id].is_imported() {
                    self.add_rel(i, E::R_TPOFF, Some(id));
                } else if ctx.args.shared {
                    self.add_rel(i, E::R_TPOFF, None);
                }
            }
        }
    }

    // Append one group to .got. Fix its size and its dynamic relocations
    // now, even though we don't yet know the values of GOT_PAGE entries.
    fn layout(&mut self, ctx: &Context<E>, builder: Builder) {
        let primary = self.groups.is_empty();
        let Builder { size, requests } = builder;
        let mut group = GotGroup {
            start: self.slots.len(),
            pageref_offsets: requests.pageref_offsets,
            ..GotGroup::default()
        };
        let mut locals = Vec::new();
        let mut private = Vec::new();
        let mut long = Vec::new();
        for key in requests.keys {
            let short = requests.short[&key];
            match key.class(ctx) {
                Class::Global if primary => {
                    let GotKey::Addr(id, _) = key else { unreachable!() };
                    *self.globals.get_mut(&id).unwrap() = short;
                }
                _ if !short => long.push(key),
                Class::Local if primary => locals.push(key),
                _ => private.push(key),
            }
        }

        // Primary: [reserved][locals][GOT_PAGE][globals][private][long].
        // Secondary: [private][GOT_PAGE][long].
        // In a secondary GOT, put the GOT_PAGE slots last in the short
        // range. That way, any excess slots can fall outside the reach
        // of $gp without pushing other short references out of range.
        if primary {
            let prefix = size.prefix::<E>(self.globals.len());
            if prefix != 0 {
                self.slots.push(Slot::Constant(0));
                for key in private.drain(..) {
                    self.add_entry(ctx, &mut group, key, false);
                }
            }
            self.primary_offset = (prefix * E::WORD_SIZE) as u64;
            self.local_gotno = (RESERVED + size.local + size.pageref_words) as u64;
            self.slots.push(Slot::Constant(0));
            self.slots.push(Slot::Constant(1 << (E::WORD_SIZE * 8 - 1)));
            for key in locals {
                self.add_entry(ctx, &mut group, key, true);
            }
        } else {
            for key in private.drain(..) {
                self.add_entry(ctx, &mut group, key, false);
            }
        }

        let start = self.slots.len() - group.start;
        group.pageref_slots = start..start + size.pageref_words;
        for _ in 0..size.pageref_words {
            // The primary GOT includes these words in its local count.
            // In a position-independent output we also relocate every
            // secondary GOT_PAGE slot, including padding, so we can fix the
            // sizes of .rel.dyn and .relr.dyn before assigning addresses.
            if !primary && ctx.args.pic {
                self.add_rel(self.slots.len(), E::R_RELATIVE, None);
            }
            self.slots.push(Slot::Constant(0));
        }
        if primary {
            // sort_dynsyms will fill the global slots.
            self.slots.resize(self.slots.len() + self.globals.len(), Slot::Constant(0));
        }
        for key in private.into_iter().chain(long) {
            self.add_entry(ctx, &mut group, key, false);
        }
        self.groups.push(group);
    }
}

fn section_name<E: Target>(ctx: &Context<E>, isec: &InputSection<E>) -> &'static [u8] {
    isec.output_section.map_or(b"", |s| ctx.output_section(s).hdr.name.as_ref())
}

pub fn compute_section_size<E: Target>(ctx: &mut Context<E>) {
    let _t = ctx.timer("mips_got");
    ctx.mips_got.as_mut().unwrap().aliases = ctx.symver_aliases.iter().copied().collect();

    // Each file normally uses one $gp. Fragments of .init and .fini
    // form a single function each, even across file boundaries.
    let mut init = Requests::default();
    let mut fini = Requests::default();
    for osec in &ctx.output_sections {
        let req = match osec.hdr.name.as_ref() as &[u8] {
            b".init" => &mut init,
            b".fini" => &mut fini,
            _ => continue,
        };
        for &m in &osec.members {
            req.scan(ctx, ctx.input_section(m));
        }
    }
    let inputs: Vec<_> = ctx
        .objs
        .par_iter()
        .map(|file| {
            let mut req = Requests::default();
            for isec in file.input_sections() {
                if isec.is_alive()
                    && isec.is_alloc()
                    && isec.has_relocations()
                    && !matches!(section_name(ctx, isec), b".init" | b".fini")
                {
                    req.scan(ctx, isec);
                }
            }
            for rel in file.cies.iter().flat_map(|cie| cie.rels(file)) {
                if let Some(key) = mips::personality_got_key(ctx, file, rel) {
                    req.add(key.canonical(ctx), false);
                }
            }
            (file.id(), req)
        })
        .collect();

    let mut got = ctx.mips_got.take().unwrap();
    // The loader resolves a symbolic REL32 through the primary GOT.
    // Include references from data and from all secondary GOTs. Thus
    // the size of the global area is known before assigning any files.
    for req in [&init, &fini].into_iter().chain(inputs.iter().map(|(_, r)| r)) {
        for &key in &req.keys {
            if let GotKey::Addr(id, _) = key
                && mips::is_dynamic(&ctx.symbols[id])
            {
                got.globals.insert(id, false);
            }
        }
    }
    for osec in &ctx.output_sections {
        for rel in &osec.abs_rels {
            if rel.kind == AbsRelKind::DynRel {
                let id = got.aliases.get(&rel.sym).copied().unwrap_or(rel.sym);
                got.globals.insert(id, false);
            }
        }
    }
    let globals = got.globals.len();
    got.num_globals = globals as u64;

    // Prefer the older of the last two groups. A small input can still
    // fit in a group that an earlier, larger input had to skip.
    let mut groups = vec![Builder::default()];
    let mut assign = |input: &Requests| {
        for i in groups.len().saturating_sub(2)..groups.len() {
            if groups[i].merge(ctx, input, i == 0, globals, false) {
                return i as u32;
            }
        }
        let mut group = Builder::default();
        group.merge(ctx, input, false, globals, true);
        groups.push(group);
        (groups.len() - 1) as u32
    };
    got.init_group = assign(&init);
    got.fini_group = assign(&fini);
    got.file_groups.resize(ctx.objs.pool_len(), 0);
    for (file, input) in inputs {
        got.file_groups[file.index()] = assign(&input);
    }
    for group in groups {
        got.layout(ctx, group);
    }
    got.hdr.shdr.sh_size.set((got.slots.len() * E::WORD_SIZE) as u64);
    ctx.mips_got = Some(got);
}

// The global GOT entries mirror the last N entries in .dynsym. Move
// their symbols to the end, then move the ones needing short offsets
// from the first $gp to the front of that range.
pub fn sort_dynsyms<E: Target>(ctx: &mut Context<E>, syms: &mut [SymbolId]) {
    let got = ctx.mips_got.as_mut().unwrap();
    let globals = std::mem::take(&mut got.globals);
    let first = stable_partition(syms, |id| !globals.contains_key(id));
    let tail = &mut syms[first..];
    assert_eq!(tail.len(), globals.len());
    stable_partition(tail, |id| globals[id]);
    let start = got.primary_offset as usize / E::WORD_SIZE + got.local_gotno as usize;
    for (i, &id) in tail.iter().enumerate() {
        got.slots[start + i] = Slot::Global(id);
        got.groups[0].indices.insert(GotKey::Addr(id, 0), start + i);
    }
}

// Fill each group's reserved slots without changing any section sizes.
// An unused slot stays zero in the file. The loader may add the load
// bias to it, but no instruction will read it.
pub fn finalize_pagerefs<E: Target>(ctx: &mut Context<E>) {
    let mut got = ctx.mips_got.take().unwrap();
    for group in &mut got.groups {
        // References into different output sections can share a GOT slot
        // if their target addresses round to the same value.
        let mut values = Vec::with_capacity(group.pageref_offsets.len());
        for (section, offset) in std::mem::take(&mut group.pageref_offsets) {
            let base = ctx.chunk_header(section).shdr.sh_addr.get();
            values.push(pageref_value::<E>(base.wrapping_add_signed(offset)));
        }
        values.sort_unstable();
        values.dedup();

        assert!(values.len() <= group.pageref_slots.len());
        let used = group.pageref_slots.start + values.len();
        if used > capacity::<E>() {
            fatal!(
                "MIPS GOT overflow: {used} words needed, only {} within reach of $gp",
                capacity::<E>()
            );
        }
        for (index, value) in group.pageref_slots.clone().zip(values) {
            got.slots[group.start + index] = Slot::Constant(value);
            group.pageref_indices.insert(value, index);
        }
    }
    ctx.mips_got = Some(got);
}

pub fn num_dynrels<E: Target>(ctx: &Context<E>) -> u64 {
    ctx.mips_got.as_ref().unwrap().rels.len() as u64
}

pub fn relr_offsets<E: Target>(ctx: &mut Context<E>) -> Vec<u64> {
    let got = ctx.mips_got.as_ref().unwrap();
    got.rels.iter().filter(|r| r.ty == E::R_RELATIVE && r.sym.is_none()).map(|r| r.offset).collect()
}

pub fn write_dynrels<E: Target>(ctx: &Context<E>, out: &mut [ElfDynRel<E>]) {
    let got = ctx.mips_got.as_ref().unwrap();
    let base = got.hdr.shdr.sh_addr.get();
    let mut iter = out.iter_mut();
    for r in &got.rels {
        if got.hdr.num_relrs != 0 && r.ty == E::R_RELATIVE && r.sym.is_none() {
            continue;
        }
        let idx = r.sym.map_or(0, |id| ctx.symbols[id].dynsym_idx(&ctx.symbols).unwrap());
        *iter.next().unwrap() = ElfDynRel::<E>::new(base + r.offset, r.ty, idx, 0);
    }
    debug_assert!(iter.next().is_none());
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    let got = ctx.mips_got.as_ref().unwrap();
    for (i, &slot) in got.slots.iter().enumerate() {
        let value = match slot {
            Slot::Constant(v) => v,
            Slot::Global(id) => {
                // Defined functions must start with their st_value so the
                // loader can distinguish them from lazy binding stubs.
                let sym = &ctx.symbols[id];
                if matches!(sym.file(), Some(FileId::Obj(_))) && !sym.is_undef() {
                    sym.addr(ctx)
                } else {
                    0
                }
            }
            Slot::Entry(GotKey::Addr(id, a)) => {
                let sym = &ctx.symbols[id];
                if mips::is_dynamic(sym) { a as u64 } else { sym.addr(ctx).wrapping_add_signed(a) }
            }
            Slot::Entry(GotKey::PageRef(id, a)) => {
                pageref_value::<E>(ctx.symbols[id].addr(ctx).wrapping_add_signed(a))
            }
            Slot::Entry(GotKey::TlsGd(id)) if ctx.symbols[id].is_imported() => 0,
            Slot::Entry(GotKey::TlsGd(_) | GotKey::TlsLd) => u64::from(!ctx.args.shared),
            Slot::Entry(GotKey::GotTp(id)) => {
                let sym = &ctx.symbols[id];
                if sym.is_imported() {
                    0
                } else if ctx.args.shared {
                    sym.addr(ctx).wrapping_sub(ctx.tls_begin)
                } else {
                    sym.addr(ctx).wrapping_sub(ctx.tp_addr)
                }
            }
            Slot::DtpOffset(id) => ctx.symbols[id].addr(ctx).wrapping_sub(ctx.dtp_addr),
        };
        Word::<E>::new(value).write(&mut buf[i * E::WORD_SIZE..]);
    }
}

fn for_each_symbol<E: Target>(ctx: &Context<E>, mut emit: impl FnMut(usize, &[u8], &[u8])) {
    for (i, &slot) in ctx.mips_got.as_ref().unwrap().slots.iter().enumerate() {
        match slot {
            Slot::Global(id) | Slot::Entry(GotKey::Addr(id, _)) => {
                emit(i, ctx.symbols[id].name(), b"$got")
            }
            Slot::Entry(GotKey::TlsGd(id)) => emit(i, ctx.symbols[id].name(), b"$tlsgd"),
            Slot::Entry(GotKey::TlsLd) => emit(i, b"", b"$tlsld"),
            Slot::Entry(GotKey::GotTp(id)) => emit(i, ctx.symbols[id].name(), b"$gottp"),
            _ => {}
        }
    }
}

pub fn compute_symtab_size<E: Target>(ctx: &mut Context<E>) {
    let mut count = 0;
    let mut size = 0;
    for_each_symbol(ctx, |_, name, suffix| {
        count += 1;
        size += (name.len() + suffix.len() + 1) as u64;
    });
    let hdr = &mut ctx.mips_got.as_mut().unwrap().hdr;
    hdr.num_local_symtab = count;
    hdr.strtab_size = size;
}

pub fn populate_symtab<E: Target>(ctx: &Context<E>, block: &mut SymtabBlock<'_>) {
    let hdr = &ctx.mips_got.as_ref().unwrap().hdr;
    if hdr.num_local_symtab == 0 {
        return;
    }
    for_each_symbol(ctx, |i, name, suffix| {
        let mut sym = ElfSym::<E>::default();
        sym.set_st_shndx(hdr.shndx);
        sym.set_st_value(hdr.shdr.sh_addr.get() + (i * E::WORD_SIZE) as u64);
        sym.set_type(STT_OBJECT);
        block.push_synthetic::<E>(name, suffix, sym);
    });
}
