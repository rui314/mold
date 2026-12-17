//! `.gnu.attributes`, merged file attributes.

use std::collections::BTreeMap;

use mold_common::error;
use mold_common::leb128::{encode_uleb, read_uleb};

use crate::arch::{Family, Target};
use crate::chunks::{ChunkHeader, ChunkId};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::FileId;

#[derive(Debug)]
pub struct GnuAttributesSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    contents: Vec<u8>,
}

pub fn supported<E: Target>() -> bool {
    E::IS_PPC64
        || matches!(E::FAMILY, Family::Ppc32 | Family::S390x | Family::Sparc64 | Family::M68k)
}

fn parse<E: Target>(
    data: &'static [u8],
    mut add: impl FnMut(u64, u64, &'static [u8]),
) -> Option<()> {
    fn uleb(p: &mut &[u8]) -> Option<u64> {
        p.iter().any(|b| b & 0x80 == 0).then(|| read_uleb(p))
    }

    let mut data = data.strip_prefix(b"A")?;
    while !data.is_empty() {
        // Older versions of mold concatenated entire .gnu.attributes
        // sections, repeating the format byte before each vendor record.
        if data.starts_with(b"A") && data.get(5..9) == Some(b"gnu\0") {
            data = &data[1..];
        }

        let size = E::read_u32(data.get(..4)?) as usize;
        let vendor = data.get(4..size)?;
        data = &data[size..];
        let Some(mut sub) = vendor.strip_prefix(b"gnu\0") else { continue };
        while !sub.is_empty() {
            let kind = sub[0];
            let size = E::read_u32(sub.get(1..5)?) as usize;
            let mut p = sub.get(5..size)?;
            sub = &sub[size..];
            if kind != ELF_TAG_FILE as u8 {
                continue;
            }
            // Even tags have an integer, odd tags a string. Tag_compatibility has both.
            while !p.is_empty() {
                let tag = uleb(&mut p)?;
                let val = if tag % 2 == 0 { uleb(&mut p)? } else { 0 };
                let mut s: &[u8] = &[];
                if tag % 2 == 1 || tag == 32 {
                    (s, p) = p.split_at(p.iter().position(|&b| b == 0)? + 1);
                }
                add(tag, val, s);
            }
        }
    }
    Some(())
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
        _ if a == 0 => b,
        _ => a,
    }
}

pub fn create<E: Target>(ctx: &mut Context<E>) {
    if !supported::<E>()
        || ctx.args.oformat_binary
        || !ctx.objs.iter().any(|f| f.gnu_attributes.is_some())
    {
        return;
    }

    let mut attrs = BTreeMap::new();
    let mut read = |file: FileId, data| {
        let result = parse::<E>(data, |tag, val, s| {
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
