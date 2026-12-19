//! If a live DIE refers to a discarded function's parameter, keep the
//! function and its signature. We can still drop unrelated lexical
//! blocks, inlined calls and call sites by treating each as a scope.
//!
//! The scan marks unconditional CU-relative references in a bitmap.
//! Defer ordinary DIE references from removable scopes until we know
//! whether the source survives.

use super::index::Bitmap;
use std::ops::Range;

// Only scopes under discarded functions have entries. A DIE belongs to
// its innermost scope, and a live scope always keeps its parent.
struct Scope {
    // Byte range of the entire DIE subtree in the input CU.
    range: Range<u32>,
    parent: Option<u32>,
    // Indices into Scopes::refs for references made by this scope.
    refs: Range<u32>,
    live: bool,
}

#[derive(Default)]
pub(super) struct Scopes {
    // Preorder, so the ranges are sorted by start and never partially overlap.
    list: Vec<Scope>,
    // CU-relative reference targets, grouped by source scope.
    refs: Vec<u32>,
}

const DW_TAG_lexical_block: u32 = 0x0b;
const DW_TAG_inlined_subroutine: u32 = 0x1d;
const DW_TAG_call_site: u32 = 0x48;
const DW_TAG_GNU_call_site: u32 = 0x4109;

impl Scopes {
    pub(super) fn is_block(tag: u32) -> bool {
        matches!(tag, DW_TAG_lexical_block | DW_TAG_inlined_subroutine)
    }

    pub(super) fn is_nested(tag: u32) -> bool {
        Self::is_block(tag) || matches!(tag, DW_TAG_call_site | DW_TAG_GNU_call_site)
    }

    pub(super) fn open(&mut self, start: u32, parent: Option<u32>) -> u32 {
        let index = self.list.len() as u32;
        self.list.push(Scope { range: start..start, parent, refs: 0..0, live: false });
        index
    }

    pub(super) fn keep(&mut self, index: u32) {
        self.list[index as usize].live = true;
    }

    pub(super) fn close(&mut self, index: u32, end: u32, refs: &[u32]) {
        // References to earlier types often account for most of a function's
        // references. Nothing before the first candidate can be discarded.
        let first = self.list[0].range.start;
        let start = self.refs.len() as u32;
        self.refs.extend(refs.iter().copied().filter(|&target| target >= first));
        let scope = &mut self.list[index as usize];
        scope.range.end = end;
        scope.refs = start..self.refs.len() as u32;
    }

    // A reference into a nested scope also falls inside all its
    // ancestors. Once we mark them live we can discard the bitmap.
    pub(super) fn mark_referenced(&mut self, marked: &Bitmap) {
        for s in &mut self.list {
            if marked.any_in(s.range.clone()) {
                s.live = true;
            }
        }
    }

    // Find the last scope starting at or before the target. If it has
    // already ended, only one of its ancestors can contain the target.
    fn owner(&self, target: u32) -> Option<u32> {
        let mut i = self.list.partition_point(|s| s.range.start <= target).checked_sub(1)?;
        while target >= self.list[i].range.end {
            i = self.list[i].parent? as usize;
        }
        Some(i as u32)
    }

    fn enqueue(list: &mut [Scope], todo: &mut Vec<u32>, index: u32) {
        let s = &mut list[index as usize];
        if !s.live {
            s.live = true;
            todo.push(index);
        }
    }

    // Incoming section-relative references become known only after all
    // CUs have been scanned. Trace them together with the CU-local roots.
    pub(super) fn dead(mut self, base: usize, targets: &[(usize, usize)]) -> Vec<Range<u32>> {
        for &(target, _) in targets {
            if let Some(i) = self.owner((target - base) as u32) {
                self.keep(i);
            }
        }
        let mut todo = Vec::new();
        for (i, s) in self.list.iter().enumerate() {
            if s.live {
                todo.push(i as u32);
            }
        }
        // Follow references only from live scopes. Otherwise two discarded
        // functions could keep each other alive through their parameters.
        while let Some(i) = todo.pop() {
            let s = &self.list[i as usize];
            let refs = s.refs.clone();
            if let Some(parent) = s.parent {
                Self::enqueue(&mut self.list, &mut todo, parent);
            }
            for &target in &self.refs[refs.start as usize..refs.end as usize] {
                if let Some(j) = self.owner(target) {
                    Self::enqueue(&mut self.list, &mut todo, j);
                }
            }
        }
        // Emit only the outermost dead ranges. The writer skips each
        // entire subtree, including the null DIE terminating its children.
        let mut end = 0;
        let mut dead = Vec::new();
        for s in self.list {
            if !s.live && s.range.start >= end {
                end = s.range.end;
                dead.push(s.range);
            }
        }
        dead
    }
}
