//! `.gnu.attributes`, merged file attributes.

use std::collections::BTreeMap;

use mold_common::error;
use mold_common::leb128::encode_uleb;

use crate::arch::{Family, Target};
use crate::chunks::{ChunkHeader, ChunkId, mips_abiflags};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::{FileId, parse_attributes};

#[derive(Debug)]
pub struct GnuAttributesSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    contents: Vec<u8>,
}

pub fn is_supported<E: Target>() -> bool {
    E::IS_PPC64
        || E::IS_MIPS
        || matches!(E::FAMILY, Family::Ppc32 | Family::S390x | Family::Sparc64 | Family::M68k)
}

// Zero means unspecified. SPARC hardware capabilities are bit masks.
fn merge<E: Target>(ctx: &Context<E>, file: FileId, tag: u64, a: u64, b: u64) -> u64 {
    let check = |x, y, what: &str| {
        if x != 0 && y != 0 && x != y && !file.is_dso() {
            error!("{}: incompatible {what} ABI", ctx.file_display(file));
        }
        if x == 0 { y } else { x }
    };

    match (E::FAMILY, tag) {
        (Family::Sparc64, 4 | 8) => a | b,
        (Family::Ppc32 | Family::Ppc64V1 | Family::Ppc64V2, 4) => {
            // Tag_GNU_Power_ABI_FP encodes two independent ABI choices.
            check(a & 3, b & 3, "floating-point") | check(a & 0xc, b & 0xc, "long double")
        }
        // The generic PowerPC vector ABI is compatible with AltiVec and SPE.
        (Family::Ppc32, 8) if a == 1 || b == 1 => a.max(b),
        (Family::Ppc32 | Family::S390x, 8) => check(a, b, "vector"),
        (Family::Ppc32, 12) if b == 3 => a,
        (Family::Ppc32, 12) => check(a, b, "struct return"),
        (Family::M68k, 4) => check(a, b, "floating-point"),
        // The MIPS ABI flags merger checks both encodings of the FP ABI.
        (Family::Mips, 4) => match &ctx.mips_abiflags {
            Some(sec) => sec.fp_abi(),
            None => mips_abiflags::merge_fp_abi(a, b).unwrap_or(a),
        },
        (Family::Mips, 8) => check(a, b, "MSA"),
        _ if a == 0 => b,
        _ => a,
    }
}

pub fn create<E: Target>(ctx: &mut Context<E>) {
    if !is_supported::<E>()
        || ctx.args.oformat_binary
        || !ctx.objs.iter().any(|f| f.gnu_attributes.is_some())
    {
        return;
    }

    let mut attrs = BTreeMap::new();
    let mut read = |file: FileId, data| {
        let result = parse_attributes::<E>(data, b"gnu\0", |tag, val, s| {
            // PowerPC DSOs can provide multiple long double ABIs.
            if file.is_dso() && (E::IS_PPC64 || E::FAMILY == Family::Ppc32) && tag == 4 {
                return;
            }
            let (old, _) = attrs.entry(tag).or_insert((0, s));
            *old = merge(ctx, file, tag, *old, val);
        });
        if result.is_none() {
            error!("{}: malformed .gnu.attributes section", ctx.file_display(file));
        }
    };

    for file in &ctx.objs {
        if let Some(i) = file.gnu_attributes {
            read(file.id().into(), file.base.section_contents(i as usize));
        }
    }
    for dso in &ctx.dsos {
        if let Some(i) = dso.base.find_section(SHT_GNU_ATTRIBUTES) {
            read(dso.id().into(), dso.base.section_contents(i));
        }
    }
    if attrs.is_empty() {
        return;
    }

    // Each length includes its own header.
    let mut contents = vec![b'A', 0, 0, 0, 0];
    contents.extend_from_slice(b"gnu\0");
    let file_offset = contents.len();
    contents.extend_from_slice(&[ELF_TAG_FILE as u8, 0, 0, 0, 0]);
    for (tag, (val, s)) in attrs {
        encode_uleb(&mut contents, tag);
        if tag % 2 == 0 {
            encode_uleb(&mut contents, val);
        }
        contents.extend_from_slice(s);
    }
    let size = contents.len() as u32;
    E::write_u32(&mut contents[1..], size - 1);
    E::write_u32(&mut contents[file_offset + 1..], size - file_offset as u32);

    let mut hdr = ChunkHeader::<E>::new(".gnu.attributes", SHT_GNU_ATTRIBUTES, 0);
    hdr.shdr.sh_size.set(contents.len() as u64);
    ctx.gnu_attributes = Some(GnuAttributesSection { hdr, contents });
    ctx.chunks.push(ChunkId::GnuAttributes);
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    buf.copy_from_slice(&ctx.gnu_attributes.as_ref().unwrap().contents);
}
