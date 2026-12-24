//! Synthetic pieces of PE output sections. For instance, the delay
//! import table, its writable IAT and its thunks need separate locations
//! because they have different protection requirements.

pub mod debug;
pub mod delay_imports;
pub mod guard;
pub mod headers;
pub mod imports;
pub mod output_section;
pub mod reloc;

use mold_common::endian::{write_ul32, write_ul64};
use mold_common::fatal;

use crate::arch::{Address, Target};
use crate::context::Context;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkId {
    LocalIat,
    Imports,
    Thunks,
    Delay,
    DelayIat,
    DelayThunks,
    DelayPdata,
    Exports,
    Guard,
    Debug,
    Resources,
    CtorList,
    PseudoReloc,
    Reloc,
}

#[derive(Clone, Copy, Default)]
pub struct Location {
    pub addr: Address,
    pub file_offset: u32,
    pub size: u32,
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, id: ChunkId, buf: &mut [u8]) {
    let loc = ctx.chunk_location(id);
    let rva = loc.addr.rva;
    match id {
        ChunkId::LocalIat => {
            for (&(_, target), slot) in ctx.local_imports.iter().zip(buf.chunks_mut(8)) {
                let addr = ctx.symbol_addr(target).unwrap();
                write_ul64(slot, ctx.image_base + u64::from(addr.rva));
            }
        }
        ChunkId::Imports => ctx.imports.write(buf, rva),
        ChunkId::Thunks => ctx.imports.write_thunks::<E>(buf, rva, ctx.chunk_rva(ChunkId::Imports)),
        ChunkId::Delay => ctx.delay_imports.write(ctx, buf),
        ChunkId::DelayIat => ctx.delay_imports.write_data(ctx, buf),
        ChunkId::DelayThunks => ctx.delay_imports.write_thunks(ctx, buf),
        ChunkId::DelayPdata => ctx.delay_imports.write_pdata(ctx, buf),
        ChunkId::Exports => ctx.exports.write(ctx, buf).unwrap_or_else(|e| fatal!("{e}")),
        ChunkId::Guard => ctx.guard.write(buf),
        ChunkId::Debug => debug::write(&ctx.args, loc, buf),
        ChunkId::Resources => ctx.resources.write(buf, rva),
        ChunkId::CtorList => {
            // The layout GNU ld's script builds for __CTOR_LIST__
            // and __DTOR_LIST__: a -1 header, the kept contributions,
            // and a zero terminator, for each list in turn.
            buf.fill(0);
            let mut off = 0;
            let mut put_sections = |ctx: &Context<E>,
                                    sections: &[crate::input_sections::SectionId],
                                    off: &mut usize,
                                    buf: &mut [u8]| {
                write_ul32(&mut buf[*off..], u32::MAX);
                write_ul32(&mut buf[*off + 4..], u32::MAX);
                *off += 8;
                for &id in sections {
                    let sec = ctx.section(id);
                    sec.write_to(ctx, id.file, &mut buf[*off..*off + sec.size as usize]);
                    *off += sec.size as usize;
                }
                *off += 8;
            };
            put_sections(ctx, &ctx.ctor_sections, &mut off, buf);
            put_sections(ctx, &ctx.dtor_sections, &mut off, buf);
            debug_assert_eq!(off, buf.len());
        }
        ChunkId::PseudoReloc => {
            // The v2 list _pei386_runtime_relocator walks: a header
            // {0, 0, 1}, then 12-byte items {iat_rva, slot_rva, 0x40}
            // (0x40 marks a 64-bit slot). The relocator computes
            // *slot = *slot - (image_base + iat_rva) + *iat, which
            // turns the statically linked address of the IAT slot
            // into the address of the imported data itself.
            // One item per auto-imported ADDR64 slot. Slots are
            // unique before layout because the frontend that
            // produces them never folds sections (no ICF).
            let mut items: Vec<(u32, u32)> = ctx
                .pseudo_relocs
                .iter()
                .map(|&(sec, off, imp)| {
                    let slot = sec.addr(&ctx.files).unwrap().rva + off;
                    let iat = ctx.symbol_addr(imp).unwrap().rva;
                    (slot, iat)
                })
                .collect();
            items.sort_unstable();
            debug_assert_eq!(buf.len(), 12 + 12 * items.len());
            buf.fill(0);
            write_ul32(&mut buf[8..], 1);
            let mut tail = &mut buf[12..];
            for (slot, iat) in items {
                let (item, rest) = tail.split_at_mut(12);
                write_ul32(&mut item[0..], iat);
                write_ul32(&mut item[4..], slot);
                write_ul32(&mut item[8..], 0x40);
                tail = rest;
            }
        }
        ChunkId::Reloc => buf.copy_from_slice(&ctx.relocs),
    }
}
