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

// The architecture codes increase with the ISA level, except that MIPS32
// branches off at MIPS II and Release 6 breaks backwards compatibility.
fn is_compatible_isa(a: u32, b: u32) -> bool {
    let (lo, hi) = (a.min(b), a.max(b));
    if hi >= EF_MIPS_ARCH_32R6 {
        return lo >= EF_MIPS_ARCH_32R6;
    }
    !matches!(
        (lo, hi),
        (EF_MIPS_ARCH_3..=EF_MIPS_ARCH_5, EF_MIPS_ARCH_32 | EF_MIPS_ARCH_32R2)
            | (EF_MIPS_ARCH_64, EF_MIPS_ARCH_32R2)
    )
}

// Merge processor-specific extensions, where zero means none. Each
// Octeon generation can run the code for the previous ones, so choose
// the latest. Other processors must match exactly.
fn merge_extensions(a: u32, b: u32, octeons: &[u32]) -> Option<u32> {
    if a == b || b == 0 {
        return Some(a);
    }
    if a == 0 {
        return Some(b);
    }
    let rank = |x| octeons.iter().position(|&y| x == y);
    Some(if rank(a)? < rank(b)? { b } else { a })
}

// Both list the Octeon processors from the oldest to the latest.
// e_flags doesn't distinguish Octeon+ from Octeon.
const OCTEON_MACHS: &[u32] = &[EF_MIPS_MACH_OCTEON, EF_MIPS_MACH_OCTEON2, EF_MIPS_MACH_OCTEON3];
const OCTEON_ISA_EXTS: &[u32] = &[
    5,  // AFL_EXT_OCTEON
    3,  // AFL_EXT_OCTEONP
    2,  // AFL_EXT_OCTEON2
    19, // AFL_EXT_OCTEON3
];

// Check the ABI of every input, including shared libraries. Only the
// object files contribute code to this output, so only their flags
// contribute to its ISA level and PIC requirements.
pub fn eflags<E: Target>(ctx: &Context<E>, expected: u32) -> u32 {
    let mut out = None;
    let objs = ctx
        .objs
        .iter()
        .filter(|f| !f.base.shdrs.is_empty())
        .map(|f| (f.id().into(), f.base.e_flags));
    let dsos = ctx.dsos.iter().map(|f| (f.id().into(), f.base.e_flags));
    for (id, flags) in objs.chain(dsos) {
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
        if !is_compatible_isa(prev & EF_MIPS_ARCH, arch) {
            error!("{file}: incompatible MIPS ISA");
        }
        if id.is_dso() {
            continue;
        }
        let mach = merge_extensions(prev & EF_MIPS_MACH, flags & EF_MIPS_MACH, OCTEON_MACHS)
            .unwrap_or_else(|| {
                error!("{file}: incompatible MIPS processor extensions");
                0
            });

        // PIC requires every input to be PIC. CPIC denotes the ABI calling
        // convention, which is needed if any input uses it.
        let mut merged = (prev | flags) & !(EF_MIPS_ARCH | EF_MIPS_MACH | EF_MIPS_PIC);
        merged |= mach;
        merged |= (prev & EF_MIPS_ARCH).max(arch);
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
            // Files specifying a processor extension in isa_ext must
            // have compatible ones. The ases bit mask can represent the union
            // of all instruction set extensions used by the inputs.
            match merge_extensions(flags.isa_ext.get(), f.isa_ext.get(), OCTEON_ISA_EXTS) {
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
