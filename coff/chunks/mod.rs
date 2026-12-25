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

use mold_common::endian::write_ul64;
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
    Ctors,
    Dtors,
    CtorsEnd,
    DtorsEnd,
    PseudoRelocs,
    AutoImportCopies,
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
        ChunkId::Ctors | ChunkId::Dtors => buf.fill(0xff),
        ChunkId::CtorsEnd | ChunkId::DtorsEnd => buf.fill(0),
        ChunkId::PseudoRelocs => crate::mingw::write_pseudo_relocs(ctx, buf),
        ChunkId::AutoImportCopies => {
            for (&(_, iat), slot) in ctx.auto_import_copies.iter().zip(buf.chunks_mut(8)) {
                let addr = ctx.symbol_addr(iat).unwrap();
                write_ul64(slot, ctx.image_base + u64::from(addr.rva));
            }
        }
        ChunkId::Reloc => buf.copy_from_slice(&ctx.relocs),
    }
}
