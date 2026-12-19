//! This file creates the export trie, the table in __LINKEDIT through which
//! dyld looks up the symbols an image exports when it binds other images'
//! references to them. It does the job of .dynsym and the hash table
//! (.gnu.hash) on ELF. The trie is a prefix tree of the exported symbols'
//! names: each edge is labeled with a piece of a name, and the node where a
//! name ends gives the symbol's address, relative to the image, and flags,
//! such as whether it is a weak definition or thread-local, or, for a
//! symbol re-exported from another library, the library and the name the
//! symbol has there.

use mold_common::leb128::{uleb_size, write_uleb};
use mold_common::warn;
use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::ChunkHeader;
use crate::context::Context;
use crate::input_files::FileId;
use crate::macho::*;
use crate::symbol::SymbolId;

#[derive(Debug)]
pub struct ExportTrieSection {
    pub hdr: ChunkHeader,
    /// The trie, encoded once when its chunk is sized (every address is
    /// final by then) and reused when copied out.
    pub contents: Vec<u8>,
}

impl ExportTrieSection {
    pub fn new() -> Self {
        let mut hdr = ChunkHeader::linkedit();
        hdr.p2align = 3;
        Self { hdr, contents: Vec::new() }
    }
}

impl Default for ExportTrieSection {
    fn default() -> Self {
        Self::new()
    }
}

/// What an export trie terminal says about a symbol.
#[derive(Clone, Copy)]
enum Export {
    /// A symbol defined in this image: flags and image-relative address.
    Addr { flags: u32, addr: u64 },
    /// A symbol re-exported from a dylib under this name (an -alias of
    /// an imported symbol): the dylib's ordinal and the name it has
    /// there.
    Reexport { ordinal: u32, name: &'static [u8] },
}

impl Export {
    /// The terminal's payload after its size: flags, then either the
    /// address or the ordinal and the re-exported name (an empty name
    /// means the same name).
    fn terminal_size(self) -> usize {
        match self {
            Self::Addr { flags, addr } => uleb_size(flags as u64) + uleb_size(addr),
            Self::Reexport { ordinal, name } => {
                uleb_size(EXPORT_SYMBOL_FLAGS_REEXPORT as u64)
                    + uleb_size(ordinal as u64)
                    + name.len()
                    + 1
            }
        }
    }
}

/// A node of the export trie under construction.
#[derive(Default)]
struct TrieNode {
    /// The edges, labeled with slices of the symbol names.
    children: Vec<(&'static [u8], Self)>,
    /// The exported symbol ending here, if any.
    export: Option<Export>,
    /// Byte range of this node in the output, excluding its children.
    offset: u32,
    end: u32,
}

impl TrieNode {
    /// A node follows its children, so their offsets have known ULEB
    /// widths. The root comes first instead and ld-prime reserves the
    /// maximum width (5 bytes for a u32) for each of its child offsets.
    fn encoded_size(&self, root: bool) -> u32 {
        let terminal = self.export.map_or(0, Export::terminal_size);
        let mut size = uleb_size(terminal as u64) + terminal + 1;
        for (label, child) in &self.children {
            let width = if root { 5 } else { uleb_size(child.offset as u64) };
            size += label.len() + 1 + width;
        }
        size as u32
    }

    /// Lay out a subtree in post-order and return the next free offset.
    fn place(&mut self, mut off: u32) -> u32 {
        for (_, child) in &mut self.children {
            off = child.place(off);
        }
        self.offset = off;
        self.end = off + self.encoded_size(false);
        self.end
    }
}

/// Builds the subtrie for a sorted run of names that all share their
/// first `depth` bytes. The run splits into children by the byte at
/// `depth`, and each child's edge label is its group's remaining
/// common prefix (for a sorted group, the common prefix of its first
/// and last name). Sibling subtries build in parallel, so
/// construction parallelizes at every branching level - splitting on
/// leading bytes alone is useless when every Mach-O symbol starts
/// with '_'. Construction stays linear in the total name length.
fn build_trie(names: &[(&'static [u8], Export)], depth: usize) -> TrieNode {
    let mut node = TrieNode::default();
    let mut rest = names;
    if let Some(&(name, export)) = rest.first()
        && name.len() == depth
    {
        node.export = Some(export);
        rest = &rest[1..];
    }
    let mut groups: Vec<&[(&'static [u8], Export)]> = Vec::new();
    while let Some(&(first, _)) = rest.first() {
        let b = first[depth];
        let n = rest.iter().take_while(|(n, _)| n[depth] == b).count();
        groups.push(&rest[..n]);
        rest = &rest[n..];
    }
    let build_child = |group: &&[(&'static [u8], Export)]| {
        let (first, export) = group[0];
        if group.len() == 1 {
            return (&first[depth..], TrieNode { export: Some(export), ..Default::default() });
        }
        let last = group[group.len() - 1].0;
        let common =
            depth + first[depth..].iter().zip(&last[depth..]).take_while(|(a, b)| a == b).count();
        (&first[depth..common], build_trie(group, common))
    };
    node.children = if names.len() >= 1024 {
        groups.par_iter().map(build_child).collect()
    } else {
        groups.iter().map(build_child).collect()
    };
    node
}

/// Encodes the export trie: dyld's index of the image's exported
/// symbols. It is a radix tree; each node holds an optional terminal
/// payload (flags and the symbol's image-relative address, both ULEB128)
/// and edges labeled with NUL-terminated string fragments pointing at
/// child nodes by ULEB128 offset within the trie. The root comes first,
/// followed by its subtrees in label order, then padding to 8 bytes.
pub fn encode_export_trie<E: Target>(ctx: &Context<E>, sorted_globals: &[SymbolId]) -> Vec<u8> {
    // An image no dyld loads has no one to look its symbols up:
    // ld-prime writes no trie at all, even with the dyld info
    // -no_fixup_chains gives a -static one.
    if ctx.args.without_dyld() {
        return Vec::new();
    }
    let exports = exports(ctx, sorted_globals);
    // Nothing exported: an empty root node (terminal size 0, no
    // children), padded to 8 bytes as ld-prime writes it.
    if exports.is_empty() {
        return vec![0; 8];
    }

    let mut root = build_trie(&exports, 0);
    let root_size = root.encoded_size(true);
    let mut size = root_size;
    for (_, child) in &mut root.children {
        size = child.place(size);
    }
    let mut buf = vec![0; (size as usize).next_multiple_of(8)];
    let (header, subtrees) = buf[..size as usize].split_at_mut(root_size as usize);
    write_node(&root, header);
    write_children(&root.children, root_size, subtrees);
    buf
}

/// The trie's entries, in name order. The caller hands over the
/// defined globals already sorted by name - the same list the symbol
/// table emits, with what the export lists leave out already made
/// private extern - so the trie never sorts.
fn exports<E: Target>(
    ctx: &Context<E>,
    sorted_globals: &[SymbolId],
) -> Vec<(&'static [u8], Export)> {
    let base = ctx.mach_header.hdr.addr;
    sorted_globals
        .par_iter()
        .filter_map(|&id| {
            let sym = &ctx.symbols[id];
            if let Some(&target) = ctx.indirect_aliases.get(&id) {
                let target = &ctx.symbols[target];
                let Some(FileId::Dylib(idx)) = target.file() else {
                    return None;
                };
                // A re-export names a load command even when references
                // in this image bind by flat lookup or to the image itself.
                let ordinal = ctx.dylibs.get(idx as usize).map_or(0, |d| d.dylib_idx);
                if ordinal <= 0 {
                    warn!("cannot re-export '{sym}': no dylib load command for '{target}'");
                    return None;
                }
                let ordinal = ordinal as u32;
                let name = if target.name() == sym.name() { b"" } else { target.name() };
                return Some((sym.name(), Export::Reexport { ordinal, name }));
            }
            // The kind bits tell a client linker (and dyld) that the
            // export is a TLV descriptor; ld64 sets them, and a
            // linker reading a stripped dylib's trie has nothing else
            // to go by.
            let mut flags = 0;
            if sym.is_weak_def() {
                flags |= EXPORT_SYMBOL_FLAGS_WEAK_DEFINITION;
            }
            if sym.is_tlv(ctx) {
                flags |= EXPORT_SYMBOL_FLAGS_KIND_THREAD_LOCAL;
            }
            let addr = if sym.is_absolute(ctx) {
                flags |= EXPORT_SYMBOL_FLAGS_KIND_ABSOLUTE;
                sym.addr(ctx)
            } else {
                sym.addr(ctx).wrapping_sub(base)
            };
            Some((sym.name(), Export::Addr { flags, addr }))
        })
        .collect()
}

/// The children of a node occupy consecutive ranges of the output.
/// Split large runs between threads, writing small subtrees in order.
fn write_children(children: &[(&[u8], TrieNode)], mut start: u32, mut buf: &mut [u8]) {
    if buf.len() >= 64 * 1024 && children.len() > 1 {
        let (left, right) = children.split_at(children.len() / 2);
        let mid = left.last().unwrap().1.end;
        let (a, b) = buf.split_at_mut((mid - start) as usize);
        rayon::join(|| write_children(left, start, a), || write_children(right, mid, b));
        return;
    }

    for (_, node) in children {
        let subtree = buf.split_off_mut(..(node.end - start) as usize).unwrap();
        let (kids, dst) = subtree.split_at_mut((node.offset - start) as usize);
        write_children(&node.children, start, kids);
        write_node(node, dst);
        start = node.end;
    }
}

/// Writes a node: its terminal - its size, then the export's flags and
/// address, or a re-export's flags, ordinal and name - or a 0, then the
/// count of its edges, each a NUL-terminated label and the child's
/// offset in the trie.
fn write_node(node: &TrieNode, dst: &mut [u8]) {
    let mut p = 0;
    match node.export {
        Some(export @ Export::Addr { flags, addr }) => {
            p += write_uleb(&mut dst[p..], export.terminal_size() as u64);
            p += write_uleb(&mut dst[p..], flags as u64);
            p += write_uleb(&mut dst[p..], addr);
        }
        Some(export @ Export::Reexport { ordinal, name }) => {
            p += write_uleb(&mut dst[p..], export.terminal_size() as u64);
            p += write_uleb(&mut dst[p..], EXPORT_SYMBOL_FLAGS_REEXPORT as u64);
            p += write_uleb(&mut dst[p..], ordinal as u64);
            dst[p..p + name.len()].copy_from_slice(name);
            p += name.len();
            dst[p] = 0;
            p += 1;
        }
        None => {
            dst[p] = 0;
            p += 1;
        }
    }
    dst[p] = node.children.len() as u8;
    p += 1;
    for (label, child) in &node.children {
        dst[p..p + label.len()].copy_from_slice(label);
        p += label.len();
        dst[p] = 0;
        p += 1;
        p += write_uleb(&mut dst[p..], child.offset as u64);
    }
    // The root's unused reserved offset bytes stay zero.
    debug_assert!(if node.offset == 0 { p <= dst.len() } else { p == dst.len() });
}
