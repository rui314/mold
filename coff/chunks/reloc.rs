//! The loader applies a base relocation to each absolute pointer in an
//! image when the actual load address differs from the preferred one.
//! Each block encodes one page, with a 4-bit type and 12-bit offset.

use rayon::prelude::*;

use crate::arch::Target;
use crate::chunks::ChunkId;
use crate::chunks::output_section::{Piece, add};
use crate::coff::*;
use crate::context::Context;
use crate::input_files::FileId;
use crate::symbol::Origin;

// The target can be in DWARF, which has no address yet. A reference
// to a section moves with the image regardless of its final RVA.
fn needs_base_reloc<E: Target>(ctx: &Context<E>, file: FileId, raw: u32) -> bool {
    let obj = &ctx.files[file.index()];
    let id = obj.symbols[raw as usize];
    if !id.is_global() {
        return matches!(obj.local_origin(file, raw), Origin::Section(..));
    }
    let sym = &ctx.symbols[ctx.canonical(id)];
    match sym.origin {
        Origin::Section(..) | Origin::ImageBase => true,
        Origin::Chunk(id) | Origin::ChunkEnd(id) => ctx.chunk_location(id).size != 0,
        _ => sym.addr.is_some_and(|a| a.section != 0),
    }
}

pub(super) fn collect<E: Target>(ctx: &Context<E>) -> Vec<u8> {
    if ctx.args.fixed {
        return Vec::new();
    }
    let _t = ctx.timer("base_relocations");
    let pointer = if E::IS_64 { IMAGE_REL_BASED_DIR64 } else { IMAGE_REL_BASED_HIGHLOW };
    let mut relocs: Vec<_> = ctx
        .output_sections
        .par_iter()
        .flat_map(|out| {
            out.members.par_iter().fold(Vec::new, |mut v, member| {
                let rva = out.hdr.virtual_address.get() + member.offset;
                match member.piece {
                    Piece::Input(id) => {
                        let file = &ctx.files[id.file.index()];
                        for r in ctx.section(id).relocs(file) {
                            if let Some(ty) = E::base_reloc(r.ty.get())
                                && needs_base_reloc(ctx, id.file, r.symbol.get())
                            {
                                v.push((add(rva, r.offset.get()), ty));
                            }
                        }
                    }
                    Piece::Synthetic(ChunkId::Thunks) if E::MACHINE == IMAGE_FILE_MACHINE_I386 => {
                        v.extend(ctx.imports.i386_relocs().map(|off| (rva + off, pointer)));
                    }
                    Piece::Synthetic(ChunkId::DelayThunks)
                        if E::MACHINE == IMAGE_FILE_MACHINE_I386 =>
                    {
                        v.extend(ctx.delay_imports.i386_relocs().map(|off| (rva + off, pointer)));
                    }
                    Piece::Synthetic(ChunkId::LocalIat) => {
                        for off in (0..member.size).step_by(E::WORD_SIZE as usize) {
                            v.push((rva + off, pointer));
                        }
                    }
                    Piece::Synthetic(id @ (ChunkId::Delay | ChunkId::DelayIat)) => {
                        for off in ctx.delay_imports.base_relocs::<E>(id) {
                            v.push((rva + off, pointer));
                        }
                    }
                    _ => (),
                }
                v
            })
        })
        .flatten_iter()
        .collect();

    // Collect in output order so the sort is usually a linear scan.
    // Relocations within a single input section can be out of order.
    relocs.par_sort_unstable();
    encode(&relocs)
}

fn encode(relocs: &[(u32, u16)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(2 * relocs.len());
    for page in relocs.chunk_by(|a, b| a.0 >> 12 == b.0 >> 12) {
        let size = (8 + 2 * page.len()).next_multiple_of(4);
        buf.extend_from_slice(&(page[0].0 & !0xfff).to_le_bytes());
        buf.extend_from_slice(&(size as u32).to_le_bytes());
        for &(addr, ty) in page {
            buf.extend_from_slice(&((ty << 12) | (addr & 0xfff) as u16).to_le_bytes());
        }
        if page.len() % 2 != 0 {
            buf.extend_from_slice(&[0; 2]);
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_page_size() {
        let buf = encode(&[(0x1008, 10), (0x2123, 3), (0x2fff, 10)]);
        assert_eq!(
            buf,
            [
                0, 16, 0, 0, 12, 0, 0, 0, 8, 0xa0, 0, 0, 0, 32, 0, 0, 12, 0, 0, 0, 0x23, 0x31,
                0xff, 0xaf,
            ]
        );
    }
}
