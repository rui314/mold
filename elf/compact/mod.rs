//! Optional post-relocation DWARF compaction. Partition the input before
//! relocation so offsets in the untouched prefix remain valid. All edits
//! are made to scratch buffers, committed together only on success.
#![allow(non_upper_case_globals)]

mod output;

use crate::chunks::OutputSectionId;
use std::ops::Range;

// Scratch space for one debug section. output::load writes the relocated
// bytes here. If the debug sections shrink overall, output::install moves
// data and ranges into a CompactedSection.
#[derive(Default)]
struct Section {
    // compute_section_headers keeps Output chunks but can move them.
    id: Option<OutputSectionId>,
    // The bytes before this offset must stay in place.
    prefix: usize,
    data: Vec<u8>,
    // An empty list means the entire buffer, as in CompactedSection.
    ranges: Vec<Range<usize>>,
}

impl Section {
    fn size(&self) -> usize {
        if self.ranges.is_empty() {
            self.data.len()
        } else {
            self.ranges.iter().map(Range::len).sum()
        }
    }
}

// Keep the relocated sections together so the DIE reader can look up
// abbreviations in .debug_abbrev as it walks .debug_info.
#[derive(Default)]
pub(crate) struct Sections {
    info: Section,
    abbrev: Section,
    line: Section,
    aranges: Section,
    rnglists: Section,
    loclists: Section,
    str_offsets: Section,
    addr: Section,
}

impl Sections {
    fn entries(&mut self) -> [(&'static str, &mut Section); 8] {
        [
            (".debug_info", &mut self.info),
            (".debug_abbrev", &mut self.abbrev),
            (".debug_line", &mut self.line),
            (".debug_aranges", &mut self.aranges),
            (".debug_rnglists", &mut self.rnglists),
            (".debug_loclists", &mut self.loclists),
            (".debug_str_offsets", &mut self.str_offsets),
            (".debug_addr", &mut self.addr),
        ]
    }
}
