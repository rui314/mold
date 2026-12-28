//! PE image headers and the optional checksum of the whole file.

use std::io::Write;

use mold_common::bytes::write_cstr;
use mold_common::endian::{read_ul16, read_ul32, write_ul16, write_ul32};
use mold_common::{fatal, warn};
use rayon::prelude::*;

use crate::arch::{Address, Target};
use crate::chunks::ChunkId;
use crate::chunks::debug;
use crate::chunks::guard::GuardTables;
use crate::coff::*;
use crate::context::Context;
use crate::symbol::Origin;

// The PE signature immediately follows the 64-byte DOS header.
const PE: usize = 64;
const COFF: usize = PE + 4;
const OPTIONAL: usize = COFF + size_of::<FileHeader>();

fn optional_size<E: Target>() -> usize {
    if E::IS_64 { size_of::<OptionalHeader64>() } else { size_of::<OptionalHeader32>() }
}

// The checksum field is at the same offset in PE32 and PE32+.
const CHECKSUM: usize = OPTIONAL + std::mem::offset_of!(OptionalHeader64, checksum);

/// Unaligned length. The first section's file offset is rounded up to
/// FileAlignment, and its RVA to SectionAlignment.
pub fn header_size<E: Target>(num_sections: usize) -> u32 {
    if num_sections > u16::MAX as usize {
        fatal!("too many output sections: {num_sections}");
    }
    (OPTIONAL + optional_size::<E>() + num_sections * size_of::<SectionHeader>()) as u32
}

// PE section names are normally truncated to eight bytes. MinGW
// tools use the COFF string table to distinguish .debug_info,
// .debug_line, etc. The table follows the (empty) symbol table.
pub fn string_table<E: Target>(ctx: &mut Context<E>) -> Vec<u8> {
    let long_names = ctx.args.long_section_names.unwrap_or_else(|| {
        ctx.args.dwarf && ctx.output_sections.iter().any(|s| s.name.starts_with(b".debug_"))
    });
    if !long_names {
        return Vec::new();
    }
    let mut table = Vec::new();
    for out in &mut ctx.output_sections {
        if out.name.len() <= 8 {
            continue;
        }
        if table.is_empty() {
            table.resize(4, 0);
        }
        out.hdr.name.fill(0);
        write!(&mut out.hdr.name[..], "/{}", table.len())
            .unwrap_or_else(|_| fatal!("COFF string table offset too large"));
        table.extend_from_slice(&out.name);
        table.push(0);
    }
    if !table.is_empty() {
        let len =
            u32::try_from(table.len()).unwrap_or_else(|_| fatal!("COFF string table too large"));
        write_ul32(&mut table, len);
    }
    table
}

pub fn write<E: Target>(ctx: &Context<E>, image: &mut [u8], names: &[u8]) {
    let mut dirs = [(0, 0); 16];
    // Directories can cover just part of a chunk. In particular
    // the import directory and IAT are both in the imports chunk,
    // and the debug directory precedes its variable-length records.
    let mut directory = |idx: usize, chunk: ChunkId, sub: Option<(u32, u32)>| {
        let loc = ctx.chunk_location(chunk);
        let (off, len) = sub.unwrap_or((0, loc.size));
        if len != 0 {
            dirs[idx] = (loc.addr.rva + off, len);
        }
    };
    directory(IMAGE_DIRECTORY_ENTRY_EXPORT, ChunkId::Exports, None);
    directory(IMAGE_DIRECTORY_ENTRY_IMPORT, ChunkId::Imports, Some(ctx.imports.directory()));
    directory(IMAGE_DIRECTORY_ENTRY_RESOURCE, ChunkId::Resources, None);
    directory(IMAGE_DIRECTORY_ENTRY_BASERELOC, ChunkId::Reloc, None);
    directory(
        IMAGE_DIRECTORY_ENTRY_DEBUG,
        ChunkId::Debug,
        Some((0, debug::directory_size(&ctx.args))),
    );
    directory(IMAGE_DIRECTORY_ENTRY_IAT, ChunkId::Imports, Some(ctx.imports.iat()));
    directory(
        IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT,
        ChunkId::Delay,
        Some(ctx.delay_imports.directory()),
    );
    if dirs[IMAGE_DIRECTORY_ENTRY_RESOURCE].1 == 0
        && let Some(rsrc) = ctx.output_sections.iter().find(|s| s.name == b".rsrc")
    {
        dirs[IMAGE_DIRECTORY_ENTRY_RESOURCE] =
            (rsrc.hdr.virtual_address.get(), rsrc.hdr.virtual_size.get());
    }

    if E::RUNTIME_FUNCTION_SIZE != 0 && ctx.pdata.size != 0 {
        let loc = ctx.pdata;
        let records = &mut image[loc.file_offset as usize..][..loc.size as usize];
        E::sort_pdata(records);
        dirs[IMAGE_DIRECTORY_ENTRY_EXCEPTION] = (loc.addr.rva, loc.size);
    }
    // The runtime provides the TLS directory and the load configuration
    // as ordinary data. Now that their relocations have been applied
    // we can inspect their contents and publish their addresses.
    if let Some(addr) = ctx.symbol_addr(ctx.syms.tls_used) {
        // Four pointers followed by SizeOfZeroFill and Characteristics.
        let size = 4 * E::WORD_SIZE + 8;
        let tls = at_address(ctx, image, addr, size as usize, "_tls_used");
        if ctx.tls_alignment > 1 {
            let align = (ctx.tls_alignment.trailing_zeros() + 1) << 20;
            let flags = &mut tls[size as usize - 4..];
            let other = read_ul32(flags) & !IMAGE_SCN_ALIGN_MASK;
            write_ul32(flags, other | align);
        }
        dirs[IMAGE_DIRECTORY_ENTRY_TLS] = (addr.rva, size);
    }
    let config = &ctx.symbols[ctx.canonical(ctx.syms.load_config)];
    if let Some(addr) = config.addr {
        // The CRT supplies the whole directory in one contribution.
        // Neither adjacent sections nor file alignment padding belong
        // to it, even if both are in the same output section.
        let Origin::Section(id, off) = config.origin else {
            fatal!("invalid location of _load_config_used");
        };
        let sec = ctx.section(id);
        let available = sec.data(&ctx.files[id.file.index()]).len().saturating_sub(off as usize);
        if available < 4 {
            fatal!("_load_config_used is missing its size field");
        }
        let data = at_address(ctx, image, addr, available, "_load_config_used");
        let len = read_ul32(data);
        if len as usize > available {
            fatal!("invalid _load_config_used size: {len}");
        }
        let data = &mut data[..len as usize];
        if ctx.args.dependent_load_flags != 0 {
            let pos = if E::IS_64 { 78 } else { 54 };
            if let Some(field) = data.get_mut(pos..pos + 2) {
                write_ul16(field, ctx.args.dependent_load_flags);
            } else {
                warn!("'_load_config_used' structure too small to include DependentLoadFlags");
            }
        }
        GuardTables::check_load_config(ctx, sec.alignment(), off, data);
        dirs[IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG] = (addr.rva, len);
    } else {
        if ctx.args.guard_cf {
            warn!("Control Flow Guard is enabled but '_load_config_used' is missing");
        }
        if ctx.args.dependent_load_flags != 0 {
            warn!("/dependentloadflag specified but '_load_config_used' is missing");
        }
    }
    let symbol_offset = if names.is_empty() {
        0
    } else {
        image[ctx.file_size as usize..].copy_from_slice(names);
        ctx.file_size
    };
    if E::IS_64 {
        write_headers(ctx, dirs, symbol_offset, image, U64::new, |_| ());
    } else {
        let word = |n| {
            U32::new(u32::try_from(n).unwrap_or_else(|_| fatal!("value {n:#x} exceeds 32 bits")))
        };
        write_headers(ctx, dirs, symbol_offset, image, word, U32::new);
    }
}

fn at_address<'a, E: Target>(
    ctx: &Context<E>,
    buf: &'a mut [u8],
    addr: Address,
    min_size: usize,
    name: &str,
) -> &'a mut [u8] {
    if let Some(sec) = ctx.output_sections.get(addr.section.wrapping_sub(1) as usize) {
        let hdr = sec.hdr;
        if let Some(size) = hdr.size.get().checked_sub(addr.offset)
            && size as usize >= min_size
        {
            let offset = hdr.data_offset.get() + addr.offset;
            return &mut buf[offset as usize..][..size as usize];
        }
    }
    fatal!("invalid location of {name}");
}

fn write_headers<E: Target, W: Default, D: Default>(
    ctx: &Context<E>,
    directories: [(u32, u32); 16],
    symbol_offset: u32,
    buf: &mut [u8],
    word: fn(u64) -> W,
    base_of_data: fn(u32) -> D,
) where
    OptionalHeader<W, D>: FileRecord,
{
    let args = &ctx.args;
    let sections = &ctx.output_sections;
    let buf = &mut buf[..header_size::<E>(sections.len()) as usize];

    // We don't emit a DOS program. Windows uses the MZ signature
    // and e_lfanew to locate the PE header.
    buf[..PE].fill(0);
    buf[..2].copy_from_slice(b"MZ");

    // Put our version in the 20-byte e_res2 field so that strings(1)
    // can identify the linker even if the image has no debug info.
    const VERSION: &str = concat!("mold ", env!("CARGO_PKG_VERSION"));
    const _: () = assert!(VERSION.len() < 20);
    write_cstr(&mut buf[40..60], VERSION.as_bytes());
    write_ul32(&mut buf[60..], PE as u32); // e_lfanew
    buf[PE..COFF].copy_from_slice(b"PE\0\0");

    let mut flags = IMAGE_FILE_EXECUTABLE_IMAGE;
    if !E::IS_64 {
        flags |= IMAGE_FILE_32BIT_MACHINE;
    }
    if args.large_address_aware.unwrap_or(E::IS_64) {
        flags |= IMAGE_FILE_LARGE_ADDRESS_AWARE;
    }
    if args.dll {
        flags |= IMAGE_FILE_DLL;
    }
    if args.fixed {
        flags |= IMAGE_FILE_RELOCS_STRIPPED;
    }
    FileHeader {
        machine: U16::new(E::MACHINE),
        num_sections: U16::new(sections.len() as u16),
        timestamp: U32::new(args.timestamp),
        symbol_offset: U32::new(symbol_offset),
        optional_header_size: U16::new(optional_size::<E>() as u16),
        characteristics: U16::new(flags),
        ..Default::default()
    }
    .write(&mut buf[COFF..]);

    let mut code_base = 0;
    let mut data_base = 0;
    let mut code = 0;
    let mut initialized = 0;
    let mut bss = 0;
    for (i, section) in sections.iter().enumerate() {
        let sh = section.hdr;
        sh.write(&mut buf[OPTIONAL + optional_size::<E>() + i * size_of::<SectionHeader>()..]);
        let flags = sh.characteristics.get();
        if flags & IMAGE_SCN_CNT_CODE != 0 {
            if code_base == 0 {
                code_base = sh.virtual_address.get();
            }
            code += sh.size.get();
        }
        if flags & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
            if data_base == 0 {
                data_base = sh.virtual_address.get();
            }
            initialized += sh.size.get();
        }
        if flags & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
            // A zero-fill section only has a size in memory.
            bss += sh.virtual_size.get().saturating_sub(sh.size.get());
        }
    }

    let entry = ctx.entry.map_or(0, |id| {
        ctx.symbol_addr(id)
            .unwrap_or_else(|| fatal!("undefined entry point: {}", ctx.symbols[id]))
            .rva
    });
    let version = |(major, minor)| [U16::new(major), U16::new(minor)];
    // An object can supply a late /subsystem directive. Apply the
    // default OS version only after all directives have been read.
    let subsystem_version = args.subsystem_version.unwrap_or((6, 0));
    OptionalHeader {
        magic: U16::new(if E::IS_64 { 0x20b } else { 0x10b }),
        linker_version: [14, 0],
        code_size: U32::new(code),
        initialized_size: U32::new(initialized),
        uninitialized_size: U32::new(bss),
        entry: U32::new(entry),
        code_base: U32::new(code_base),
        data_base: base_of_data(data_base),
        image_base: word(ctx.image_base),
        section_align: U32::new(args.section_align),
        file_align: U32::new(args.file_align),
        os_version: version(args.os_version.unwrap_or(subsystem_version)),
        image_version: version(args.version),
        subsystem_version: version(subsystem_version),
        image_size: U32::new(ctx.image_size),
        headers_size: U32::new(ctx.headers_size),
        subsystem: U16::new(args.subsystem.unwrap()),
        dll_characteristics: U16::new(dll_characteristics(ctx)),
        stack_reserve: word(args.stack.0),
        stack_commit: word(args.stack.1),
        heap_reserve: word(args.heap.0),
        heap_commit: word(args.heap.1),
        num_directories: U32::new(directories.len() as u32),
        directories: directories.map(|(rva, size)| [U32::new(rva), U32::new(size)]),
        ..Default::default()
    }
    .write(&mut buf[OPTIONAL..]);
}

/// The PDB's section header stream is a copy of the PE section table.
pub fn section_headers<E: Target>(image: &[u8], count: usize) -> &[u8] {
    &image[OPTIONAL + optional_size::<E>()..header_size::<E>(count) as usize]
}

fn dll_characteristics<E: Target>(ctx: &Context<E>) -> u16 {
    let args = &ctx.args;
    let mut flags = 0;
    if E::IS_64 && args.high_entropy_va {
        flags |= IMAGE_DLL_CHARACTERISTICS_HIGH_ENTROPY_VA;
    }
    if args.dynamic_base {
        flags |= IMAGE_DLL_CHARACTERISTICS_DYNAMIC_BASE;
    }
    if args.integrity_check {
        flags |= IMAGE_DLL_CHARACTERISTICS_FORCE_INTEGRITY;
    }
    if args.nx_compat {
        flags |= IMAGE_DLL_CHARACTERISTICS_NX_COMPAT;
    }
    if !args.allow_isolation {
        flags |= IMAGE_DLL_CHARACTERISTICS_NO_ISOLATION;
    }
    if args.no_seh || ctx.guard.no_seh {
        flags |= IMAGE_DLL_CHARACTERISTICS_NO_SEH;
    }
    if !args.allow_bind {
        flags |= IMAGE_DLL_CHARACTERISTICS_NO_BIND;
    }
    if args.app_container {
        flags |= IMAGE_DLL_CHARACTERISTICS_APPCONTAINER;
    }
    if args.wdm_driver {
        flags |= IMAGE_DLL_CHARACTERISTICS_WDM_DRIVER;
    }
    if args.guard_cf {
        flags |= IMAGE_DLL_CHARACTERISTICS_GUARD_CF;
    }
    if args.ts_aware {
        flags |= IMAGE_DLL_CHARACTERISTICS_TERMINAL_SERVER_AWARE;
    }
    flags
}

/// /release requests the one's-complement sum of the little-endian
/// words of the image (excluding the checksum itself), plus the length.
pub fn write_checksum(buf: &mut [u8]) {
    write_ul32(&mut buf[CHECKSUM..], 0);
    // Sum in 64 bits so we can postpone folding carries until the end.
    // Split on word boundaries, padding only the last word if necessary.
    let mut sum: u64 = buf
        .par_chunks(1 << 20)
        .map(|chunk| {
            let (words, end) = chunk.as_chunks::<2>();
            let sum: u64 = words.iter().map(|w| u64::from(read_ul16(w))).sum();
            sum + u64::from(end.first().copied().unwrap_or(0))
        })
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let checksum = (sum as u32).wrapping_add(buf.len() as u32);
    write_ul32(&mut buf[CHECKSUM..], checksum);
}

#[cfg(test)]
mod tests {
    use crate::arch::X86_64;
    use crate::chunks::output_section::OutputSection;
    use mold_common::endian::read_ul64;

    use super::*;

    #[test]
    fn image_headers() {
        let args = crate::cmdline::Args {
            section_align: 4096,
            file_align: 512,
            os_version: Some((6, 3)),
            subsystem: Some(IMAGE_SUBSYSTEM_WINDOWS_CUI),
            subsystem_version: Some((6, 1)),
            version: (11, 5),
            timestamp: 777,
            dll: true,
            large_address_aware: Some(true),
            dynamic_base: true,
            high_entropy_va: true,
            nx_compat: true,
            guard_cf: true,
            allow_isolation: true,
            allow_bind: true,
            ..Default::default()
        };
        let mut ctx = Context::<X86_64>::new(args);
        let entry = ctx.symbols.intern(b"entry");
        ctx.symbols[entry].addr = Some(Address { rva: 0x1010, section: 1, offset: 0x10 });
        ctx.entry = Some(entry);
        ctx.image_size = 0x5000;
        ctx.headers_size = 1024;
        let mut directories = [(0, 0); 16];
        directories[1] = (0x3020, 40);

        let section = |rva, size, vsize, flags| SectionHeader {
            virtual_address: U32::new(rva),
            size: U32::new(size),
            virtual_size: U32::new(vsize),
            characteristics: U32::new(flags),
            ..Default::default()
        };
        let sections = [
            section(0x1000, 512, 347, IMAGE_SCN_CNT_CODE),
            section(0x2000, 512, 253, IMAGE_SCN_CNT_CODE),
            section(0x3000, 512, 89, IMAGE_SCN_CNT_INITIALIZED_DATA),
            section(0x4000, 0, 2200, IMAGE_SCN_CNT_UNINITIALIZED_DATA),
        ];
        for hdr in sections {
            ctx.output_sections.push(OutputSection { hdr, ..OutputSection::new(b"") });
        }
        let mut buf = [0xcc; 1024];
        write_headers(&ctx, directories, 0, &mut buf, U64::new, |_| ());
        assert_eq!(&buf[..2], b"MZ");
        assert_eq!(read_ul32(&buf[60..]), 64);
        let pe = &buf[read_ul32(&buf[60..]) as usize..];
        assert_eq!(&pe[..4], b"PE\0\0");
        assert_eq!(read_ul16(&pe[4..]), IMAGE_FILE_MACHINE_AMD64);
        assert_eq!(read_ul16(&pe[6..]), 4);
        assert_eq!(read_ul32(&pe[8..]), 777);
        assert_eq!(read_ul16(&pe[20..]), 240);
        assert_eq!(read_ul16(&pe[22..]), 0x2022);
        let opt = &pe[24..];
        assert_eq!(read_ul16(opt), 0x20b);
        assert_eq!(read_ul32(&opt[4..]), 1024);
        assert_eq!(read_ul32(&opt[8..]), 512);
        assert_eq!(read_ul32(&opt[12..]), 2200);
        assert_eq!(read_ul32(&opt[16..]), 0x1010);
        assert_eq!(read_ul32(&opt[20..]), 0x1000);
        assert_eq!(read_ul64(&opt[24..]), 0x180000000);
        assert_eq!(&opt[40..52], &[6, 0, 3, 0, 11, 0, 5, 0, 6, 0, 1, 0]);
        assert_eq!(read_ul32(&opt[64..]), 0);
        assert_eq!(read_ul16(&opt[70..]), 0x4160);
        assert_eq!(read_ul32(&opt[108..]), 16);
        assert_eq!(read_ul32(&opt[120..]), 0x3020);
        assert_eq!(read_ul32(&opt[124..]), 40);
        assert_eq!(&opt[360..400], sections[3].as_bytes());
        assert_eq!(section_headers::<X86_64>(&buf, sections.len()), &opt[240..400]);
        let end = header_size::<X86_64>(sections.len()) as usize;
        assert_eq!(end, 488);
        assert!(buf[end..].iter().all(|&b| b == 0xcc));
    }

    #[test]
    fn checksum() {
        // A sum of 0xffff words folds to 0xffff, regardless of how many
        // there are. Exercise a partial last word in a separate chunk.
        let mut buf = vec![0xff; (1 << 20) + 1];
        write_checksum(&mut buf);
        assert_eq!(read_ul32(&buf[CHECKSUM..]), buf.len() as u32 + 255);

        // An existing checksum must not contribute to the next one.
        buf.pop();
        write_checksum(&mut buf);
        assert_eq!(read_ul32(&buf[CHECKSUM..]), buf.len() as u32 + 0xffff);
    }
}
