//! `.MIPS.abiflags`, the instruction set and ABI requirements of a MIPS file.
//!
//! MIPS originally encoded the ISA level and ABI in the ELF header's
//! `e_flags` field. The `.MIPS.abiflags` section gives more detail, such
//! as the sizes of the registers used by the code and which floating-point
//! calling convention it uses. Older files may specify the latter only in
//! `.gnu.attributes`.
//!
//! We need a single set of requirements for the output. For example, we
//! can link MIPS32 code with MIPS32r2 code if we mark the output as r2.
//! But if two files disagree on how to pass a floating-point argument,
//! a call from one to the other wouldn't work. We check for such conflicts
//! after we know which archive members will be included in the link.

use mold_common::{error, fatal};

use crate::arch::Target;
use crate::chunks::{ChunkHeader, ChunkId};
use crate::context::Context;
use crate::elf::*;
use crate::input_files::parse_attributes;

// Each processor can run code for all processors to its left in the
// same row. VR5400 and VR5500 are separate branches because VR5500
// lacks VR5400's multimedia instructions.
//
// Each pair is the EF_MIPS_MACH byte in e_flags and the isa_ext field
// in .MIPS.abiflags. Only the latter distinguishes Octeon+ from Octeon.
// Zero means unspecified.
const PROCESSORS: &[&[(u32, u32)]] = &[
    &[(0x8b, 5), (0x8b, 3), (0x8d, 2), (0x8e, 19)], // Octeon, Octeon+, II, III
    &[(0xa2, 0), (0xa3, 0), (0xa4, 0)],             // GS464, GS464E, GS264E
    &[(0x83, 9), (0x88, 13)],                       // VR4100, VR4111
    &[(0x83, 9), (0x87, 14)],                       // VR4100, VR4120
];

fn merge_extension(a: u32, b: u32, field: impl Fn((u32, u32)) -> u32) -> Option<u32> {
    if a == 0 || b == 0 || a == b {
        return Some(a.max(b));
    }
    for row in PROCESSORS {
        let index = |x| row.iter().position(|&cpu| field(cpu) == x);
        if let (Some(i), Some(j)) = (index(a), index(b)) {
            return Some(field(row[i.max(j)]));
        }
    }
    None
}

const ISA_MASK: u32 = EF_MIPS_ARCH | EF_MIPS_MACH;

// Select one of the two input ISAs. A processor branches off the base
// ISA encoded in its own e_flags. For example, XLR and MIPS64r2 both
// extend MIPS64, but MIPS64r2 doesn't include the XLR instructions.
fn merge_isa(a: u32, b: u32) -> Option<u32> {
    let (lo, hi) = (a.min(b), a.max(b));
    let arch = hi & EF_MIPS_ARCH;
    if lo & EF_MIPS_ARCH == arch {
        let mach = merge_extension(lo & EF_MIPS_MACH, hi & EF_MIPS_MACH, |cpu| cpu.0 << 16)?;
        return Some(arch | mach);
    }
    if lo & EF_MIPS_MACH != 0 {
        return None;
    }

    // MIPS32 branches off at MIPS II. Release 6 starts a new family.
    match arch {
        EF_MIPS_ARCH_32 => (lo <= EF_MIPS_ARCH_2).then_some(hi),
        EF_MIPS_ARCH_32R2 => (lo <= EF_MIPS_ARCH_2 || lo == EF_MIPS_ARCH_32).then_some(hi),
        EF_MIPS_ARCH_32R6 | EF_MIPS_ARCH_64R6 => (lo == EF_MIPS_ARCH_32R6).then_some(hi),
        _ => Some(hi),
    }
}

// Check the ABI of every input, including shared libraries. Only the
// object files contribute code to this output, so only their flags
// contribute to its ISA level and PIC requirements.
pub fn eflags<E: Target>(ctx: &Context<E>, expected: u32) -> u32 {
    let objs = || {
        ctx.objs
            .iter()
            .filter(|f| !f.base.shdrs.is_empty())
            .map(|f| (f.id().into(), f.base.e_flags))
    };
    let dsos = ctx.dsos.iter().map(|f| (f.id().into(), f.base.e_flags));

    // Start with the highest base ISA so the result is independent of
    // input order. MIPS IV and MIPS32 are incomparable, but a MIPS64
    // input lets us link all three.
    let mut out = objs().map(|(_, flags)| flags).max_by_key(|f| f & EF_MIPS_ARCH);
    for (id, flags) in objs().chain(dsos) {
        let file = ctx.file_display(id);
        let abi = flags & (EF_MIPS_ABI | EF_MIPS_ABI2);
        let arch = flags & EF_MIPS_ARCH;
        // O32 predates the ABI field and may leave it unset.
        if abi != expected && !(expected == EF_MIPS_ABI_O32 && abi == 0) {
            fatal!("{file}: unsupported MIPS ABI: 0x{abi:x}");
        }
        if flags & EF_MIPS_ARCH_ASE_M16 != 0 {
            fatal!("{file}: MIPS16 is not supported");
        }
        if flags & EF_MIPS_ARCH_ASE_MICROMIPS != 0 {
            fatal!("{file}: microMIPS is not supported");
        }
        if arch > EF_MIPS_ARCH_64R6 {
            fatal!("{file}: unknown MIPS architecture: 0x{arch:x}");
        }

        let prev = out.unwrap_or(flags);
        if (prev ^ flags) & EF_MIPS_NAN2008 != 0 {
            error!("{file}: cannot mix NaN2008 and legacy NaN encodings");
        }
        if (prev ^ flags) & EF_MIPS_FP64 != 0 {
            error!("{file}: incompatible floating-point ABI (EF_MIPS_FP64)");
        }
        let mask = if id.is_dso() { EF_MIPS_ARCH } else { ISA_MASK };
        let Some(isa) = merge_isa(prev & mask, flags & mask) else {
            error!("{file}: incompatible MIPS ISA");
            continue;
        };
        if id.is_dso() {
            continue;
        }

        // PIC requires every input to be PIC. CPIC denotes the ABI calling
        // convention, which is needed if any input uses it.
        let mut merged = (prev | flags) & !(ISA_MASK | EF_MIPS_PIC);
        merged |= isa;
        merged |= prev & flags & EF_MIPS_PIC;
        if (prev | flags) & EF_MIPS_PIC != 0 {
            merged |= EF_MIPS_CPIC;
        }
        out = Some(merged);
    }
    out.unwrap_or(expected)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct AbiFlags<E: Target> {
    version: U16<E>,
    isa_level: u8,
    isa_rev: u8,
    gpr_size: u8,
    cpr1_size: u8,
    cpr2_size: u8,
    fp_abi: u8,
    isa_ext: U32<E>,
    ases: U32<E>,
    flags1: U32<E>,
    flags2: U32<E>,
}

// SAFETY: All fields are byte-backed with alignment one and no padding.
unsafe impl<E: Target> FileRecord for AbiFlags<E> {}

#[derive(Debug)]
pub struct MipsAbiFlagsSection<E: Target> {
    pub hdr: ChunkHeader<E>,
    flags: AbiFlags<E>,
}

impl<E: Target> MipsAbiFlagsSection<E> {
    pub(super) fn fp_abi(&self) -> u64 {
        self.flags.fp_abi.into()
    }
}

// Both .MIPS.abiflags and Tag_GNU_MIPS_ABI_FP use this encoding.
const DOUBLE: u64 = 1;
const FPXX: u64 = 5;
const FP64: u64 = 6;
const FP64A: u64 = 7;

// The values describe calling conventions, so taking the largest
// value would be wrong. FPXX can use either 32- or 64-bit registers
// and is compatible with DOUBLE, FP64 and FP64A. FP64A is an FP64
// subset that avoids odd-numbered single-precision registers. Mixing
// the two requires the full FP64 convention. Zero means unspecified.
pub(super) fn merge_fp_abi(a: u64, b: u64) -> Option<u64> {
    match (a.min(b), a.max(b)) {
        (0, x) => Some(x),
        (DOUBLE, FPXX) => Some(DOUBLE),
        (FPXX, x @ (FP64 | FP64A)) => Some(x),
        (FP64, FP64A) => Some(FP64),
        _ if a == b => Some(a),
        _ => None,
    }
}

pub fn create<E: Target>(ctx: &mut Context<E>) {
    // e_flags also covers objects predating .MIPS.abiflags. The latter
    // distinguishes revisions 3 and 5, both encoded as r2 in e_flags.
    let (isa_level, isa_rev) = match ctx.e_flags & EF_MIPS_ARCH {
        EF_MIPS_ARCH_1 => (1, 0),
        EF_MIPS_ARCH_2 => (2, 0),
        EF_MIPS_ARCH_3 => (3, 0),
        EF_MIPS_ARCH_4 => (4, 0),
        EF_MIPS_ARCH_5 => (5, 0),
        EF_MIPS_ARCH_32 => (32, 1),
        EF_MIPS_ARCH_64 => (64, 1),
        EF_MIPS_ARCH_32R2 => (32, 2),
        EF_MIPS_ARCH_64R2 => (64, 2),
        EF_MIPS_ARCH_32R6 => (32, 6),
        EF_MIPS_ARCH_64R6 => (64, 6),
        _ => unreachable!(),
    };
    let mut flags = AbiFlags::<E> { isa_level, isa_rev, ..Default::default() };

    // The most demanding input may predate .MIPS.abiflags.
    let mach = (ctx.e_flags & EF_MIPS_MACH) >> 16;
    if let Some(&(_, ext)) = PROCESSORS.iter().flat_map(|&row| row).find(|&&(m, _)| m == mach) {
        flags.isa_ext.set(ext);
    }

    let mut found = false;
    for file in &ctx.objs {
        let mut fp = 0;
        if let Some(i) = file.base.find_section(SHT_MIPS_ABIFLAGS) {
            let data = file.base.section_contents(i);
            if data.len() != size_of::<AbiFlags<E>>() {
                fatal!("{file}: invalid .MIPS.abiflags size");
            }
            let f = AbiFlags::<E>::parse(data);
            if f.version.get() != 0 {
                fatal!("{file}: unsupported .MIPS.abiflags version: {}", f.version.get());
            }
            const ASE_MIPS16: u32 = 0x400;
            const ASE_MICROMIPS: u32 = 0x800;
            if f.ases.get() & (ASE_MIPS16 | ASE_MICROMIPS) != 0 {
                fatal!("{file}: MIPS16 and microMIPS are not supported");
            }
            if (f.isa_rev == 6) != (file.base.e_flags & EF_MIPS_ARCH >= EF_MIPS_ARCH_32R6) {
                error!("{file}: inconsistent MIPS ISA revision in .MIPS.abiflags and e_flags");
            }
            match merge_extension(flags.isa_ext.get(), f.isa_ext.get(), |cpu| cpu.1) {
                Some(ext) => flags.isa_ext.set(ext),
                None => error!("{file}: incompatible MIPS ISA extensions"),
            }
            flags.isa_rev = flags.isa_rev.max(f.isa_rev);
            flags.gpr_size = flags.gpr_size.max(f.gpr_size);
            flags.cpr1_size = flags.cpr1_size.max(f.cpr1_size);
            flags.cpr2_size = flags.cpr2_size.max(f.cpr2_size);
            flags.ases.set(flags.ases.get() | f.ases.get());
            flags.flags1.set(flags.flags1.get() | f.flags1.get());
            flags.flags2.set(flags.flags2.get() | f.flags2.get());
            fp = u64::from(f.fp_abi);
            found = true;
        }
        // Older objects may describe the floating-point ABI only in
        // .gnu.attributes. Include those when emitting .MIPS.abiflags.
        if fp == 0
            && let Some(i) = file.gnu_attributes
        {
            let data = file.base.section_contents(i as usize);
            let result = parse_attributes::<E>(data, b"gnu\0", |tag, val, _| {
                if tag == 4 {
                    fp = val;
                }
            });
            if result.is_none() {
                fatal!("{file}: malformed .gnu.attributes section");
            }
            if matches!(fp, FP64 | FP64A) {
                flags.cpr1_size = flags.cpr1_size.max(2); // AFL_REG_64
            }
            if matches!(fp, DOUBLE | FP64) && isa_level >= 32 {
                flags.flags1.set(flags.flags1.get() | 1); // AFL_FLAGS1_ODDSPREG
            }
        }
        match merge_fp_abi(flags.fp_abi.into(), fp).and_then(|v| u8::try_from(v).ok()) {
            Some(v) => flags.fp_abi = v,
            None => error!("{file}: incompatible floating-point ABI"),
        }
    }
    if !found || ctx.args.oformat_binary {
        return;
    }

    let size = size_of::<AbiFlags<E>>() as u64;
    let mut hdr = ChunkHeader::<E>::new(".MIPS.abiflags", SHT_MIPS_ABIFLAGS, SHF_ALLOC as u64);
    hdr.shdr.sh_size.set(size);
    hdr.shdr.sh_entsize.set(size);
    hdr.shdr.sh_addralign.set(8);
    ctx.mips_abiflags = Some(MipsAbiFlagsSection { hdr, flags });
    ctx.chunks.push(ChunkId::MipsAbiFlags);
}

pub fn copy_buf<E: Target>(ctx: &Context<E>, buf: &mut [u8]) {
    ctx.mips_abiflags.as_ref().unwrap().flags.write(buf);
}
