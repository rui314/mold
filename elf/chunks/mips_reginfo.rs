//! `.reginfo` (O32 and N32) and `.MIPS.options` (N64), MIPS register information.
//!
//! The assembler records which general-purpose and coprocessor registers
//! a file uses. We OR the masks together to get the register usage of the
//! whole program. N64 puts this information in an `ODK_REGINFO` record in
//! `.MIPS.options` and pads the general-purpose register mask to eight bytes.
//!
//! The record also contains the value of `$gp` used to compute GP-relative
//! offsets in this file. If the input is the result of a partial link, its
//! offsets may already have that value subtracted from them. We keep each
//! input's value (called GP0 in the ABI) so we can add it back before
//! subtracting the new GP. For `-r` we use zero as the output GP.

use mold_common::fatal;

use crate::arch::Target;
use crate::chunks::{ChunkHeader, ChunkId, mips_got};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::ObjId;

#[derive(Debug)]
pub struct MipsReginfoSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    gprmask: u32,
    cprmask: [u32; 4],
    gp0: Vec<u64>,
}

// A local GP-relative relocation computes S + A + GP0 - GP. An object
// with no register information uses zero for GP0.
pub fn gp0<E: Target>(ctx: &Context<E>, file: ObjId) -> u64 {
    ctx.mips_reginfo.as_ref().map_or(0, |sec| sec.gp0[file.index()])
}

pub fn create<E: Target>(ctx: &mut Context<E>) {
    let mut gprmask = 0;
    let mut cprmask = [0; 4];
    let mut gp0 = vec![0; ctx.objs.pool_len()];
    let mut found = false;

    for file in &ctx.objs {
        let mut input_gp = None;
        // Both formats store the GPR mask in the first word, followed
        // by four 32-bit coprocessor masks and one word for GP0. On
        // N64 the GPR mask occupies the first four bytes of its word.
        let mut merge = |data: &[u8]| {
            if data.len() != E::WORD_SIZE * 2 + 16 {
                fatal!("{file}: invalid MIPS register information size");
            }
            gprmask |= E::read_u32(data);
            for (i, mask) in cprmask.iter_mut().enumerate() {
                *mask |= E::read_u32(&data[E::WORD_SIZE + i * 4..]);
            }
            let gp = Word::<E>::parse(&data[E::WORD_SIZE + 16..]).get();
            if input_gp.replace(gp).is_some_and(|prev| prev != gp) {
                fatal!("{file}: conflicting input GP values");
            }
        };

        if !E::IS_64
            && let Some(i) = file.base.find_section(SHT_MIPS_REGINFO)
        {
            merge(file.base.section_contents(i));
        } else if let Some(i) = file.base.find_section(SHT_MIPS_OPTIONS) {
            // Each option starts with an eight-byte header. The first
            // two bytes give the kind and total size including the header.
            // GNU ld -r can emit several ODK_REGINFO descriptors.
            let mut data = file.base.section_contents(i);
            while !data.is_empty() {
                if data.len() < 8 || data[1] < 8 || data.len() < data[1] as usize {
                    fatal!("{file}: malformed .MIPS.options section");
                }
                let (opt, rest) = data.split_at(data[1] as usize);
                if opt[0] as u32 == ODK_REGINFO {
                    merge(&opt[8..]);
                }
                data = rest;
            }
        }
        if let Some(gp) = input_gp {
            gp0[file.id().index()] = gp;
            found = true;
        }
    }
    if !found {
        return;
    }

    let mut hdr = if E::IS_64 {
        ChunkHeader::<E>::new(
            ".MIPS.options",
            SHT_MIPS_OPTIONS,
            (SHF_ALLOC | SHF_MIPS_NOSTRIP) as u64,
        )
    } else {
        ChunkHeader::<E>::new(".reginfo", SHT_MIPS_REGINFO, SHF_ALLOC as u64)
    };
    hdr.shdr.sh_size.set(if E::IS_64 { 40 } else { 24 });
    hdr.shdr.sh_entsize.set(if E::IS_64 { 1 } else { 24 });
    hdr.shdr.sh_addralign.set(E::WORD_SIZE as u64);
    ctx.mips_reginfo = Some(MipsReginfoSection { hdr, gprmask, cprmask, gp0 });
    if !ctx.args.oformat_binary {
        ctx.chunks.push(ChunkId::MipsReginfo);
    }
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    let sec = ctx.mips_reginfo.as_ref().unwrap();
    buf.fill(0);
    let data = if E::IS_64 {
        buf[0] = ODK_REGINFO as u8;
        buf[1] = 40;
        &mut buf[8..]
    } else {
        buf
    };
    E::write_u32(data, sec.gprmask);
    for (i, mask) in sec.cprmask.iter().enumerate() {
        E::write_u32(&mut data[E::WORD_SIZE + i * 4..], *mask);
    }
    // There is room for a single GP in the output record. With multiple
    // GOTs we publish the first group's GP, the value of the _gp symbol.
    let gp = if ctx.args.relocatable { 0 } else { mips_got::gp(ctx) };
    Word::<E>::new(gp).write(&mut data[E::WORD_SIZE + 16..]);
}
