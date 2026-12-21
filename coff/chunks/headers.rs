//! PE32+ image headers and the optional checksum of the whole file.

use mold_common::endian::{read_ul16, write_ul16, write_ul32};
use mold_common::fatal;
use rayon::prelude::*;

use crate::cmdline::Args;
use crate::coff::*;

// The DOS executable is followed by the PE signature, the COFF file
// header, the optional header (mandatory for images) and the section
// headers, in that order.
const PE: usize = 128;
const COFF: usize = PE + 4;
const OPTIONAL: usize = COFF + size_of::<FileHeader>();
const SECTIONS: usize = OPTIONAL + size_of::<OptionalHeader>();
const CHECKSUM: usize = OPTIONAL + std::mem::offset_of!(OptionalHeader, checksum);

/// Unaligned length. The first section's file offset is rounded up to
/// FileAlignment, and its RVA to SectionAlignment.
pub fn header_size(num_sections: usize) -> u32 {
    if num_sections > u16::MAX as usize {
        fatal!("too many output sections: {num_sections}");
    }
    (SECTIONS + num_sections * size_of::<SectionHeader>()) as u32
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct OptionalHeader {
    magic: U16,
    linker_version: [u8; 2],
    code_size: U32,
    initialized_size: U32,
    uninitialized_size: U32,
    entry: U32,
    code_base: U32,
    image_base: U64,
    section_align: U32,
    file_align: U32,
    os_version: [U16; 2],
    image_version: [U16; 2],
    subsystem_version: [U16; 2],
    win32_version: U32,
    image_size: U32,
    headers_size: U32,
    checksum: U32,
    subsystem: U16,
    dll_characteristics: U16,
    stack_reserve: U64,
    stack_commit: U64,
    heap_reserve: U64,
    heap_commit: U64,
    loader_flags: U32,
    num_directories: U32,
    directories: [[U32; 2]; 16],
}

const _: () = assert!(size_of::<OptionalHeader>() == 240 && align_of::<OptionalHeader>() == 1);
// SAFETY: all fields are bytes or byte-backed integers, with no padding.
unsafe impl FileRecord for OptionalHeader {}

pub struct Headers {
    pub machine: u16,
    pub image_base: u64,
    pub entry: u32,
    pub subsystem: u16,
    pub image_size: u32,
    pub headers_size: u32,
    pub directories: [(u32, u32); 16],
}

impl Headers {
    pub fn write(&self, args: &Args, sections: &[SectionHeader], buf: &mut [u8]) {
        let buf = &mut buf[..header_size(sections.len()) as usize];
        write_dos_stub(&mut buf[..PE]);
        buf[PE..COFF].copy_from_slice(b"PE\0\0");

        let mut flags = IMAGE_FILE_EXECUTABLE_IMAGE;
        if args.large_address_aware {
            flags |= IMAGE_FILE_LARGE_ADDRESS_AWARE;
        }
        if args.dll {
            flags |= IMAGE_FILE_DLL;
        }
        if args.fixed {
            flags |= IMAGE_FILE_RELOCS_STRIPPED;
        }
        FileHeader {
            machine: U16::new(self.machine),
            num_sections: U16::new(sections.len() as u16),
            timestamp: U32::new(args.timestamp),
            optional_header_size: U16::new(size_of::<OptionalHeader>() as u16),
            characteristics: U16::new(flags),
            ..Default::default()
        }
        .write(&mut buf[COFF..]);

        let mut code_base = 0;
        let mut code = 0;
        let mut initialized = 0;
        let mut bss = 0;
        for sh in sections {
            let flags = sh.characteristics.get();
            if flags & IMAGE_SCN_CNT_CODE != 0 {
                if code_base == 0 {
                    code_base = sh.virtual_address.get();
                }
                code += sh.size.get();
            }
            if flags & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
                initialized += sh.size.get();
            }
            if flags & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
                // A zero-fill section only has a size in memory.
                bss += sh.virtual_size.get().saturating_sub(sh.size.get());
            }
        }

        let version = |(major, minor)| [U16::new(major), U16::new(minor)];
        // An object can supply a late /subsystem directive. Apply the
        // default OS version only after all directives have been read.
        let subsystem_version = args.subsystem_version.unwrap_or((6, 0));
        OptionalHeader {
            magic: U16::new(0x20b),
            linker_version: [14, 0],
            code_size: U32::new(code),
            initialized_size: U32::new(initialized),
            uninitialized_size: U32::new(bss),
            entry: U32::new(if args.no_entry { 0 } else { self.entry }),
            code_base: U32::new(code_base),
            image_base: U64::new(self.image_base),
            section_align: U32::new(args.section_align),
            file_align: U32::new(args.file_align),
            os_version: version(args.os_version.unwrap_or(subsystem_version)),
            image_version: version(args.version),
            subsystem_version: version(subsystem_version),
            image_size: U32::new(self.image_size),
            headers_size: U32::new(self.headers_size),
            subsystem: U16::new(self.subsystem),
            dll_characteristics: U16::new(dll_characteristics(args)),
            stack_reserve: U64::new(args.stack.0),
            stack_commit: U64::new(args.stack.1),
            heap_reserve: U64::new(args.heap.0),
            heap_commit: U64::new(args.heap.1),
            num_directories: U32::new(self.directories.len() as u32),
            directories: self.directories.map(|(rva, size)| [U32::new(rva), U32::new(size)]),
            ..Default::default()
        }
        .write(&mut buf[OPTIONAL..]);

        SectionHeader::write_all(sections, &mut buf[SECTIONS..]);
    }
}

fn dll_characteristics(args: &Args) -> u16 {
    let mut flags = 0;
    if args.high_entropy_va {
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
    if !args.allow_bind {
        flags |= IMAGE_DLL_CHARACTERISTICS_NO_BIND;
    }
    if args.app_container {
        flags |= IMAGE_DLL_CHARACTERISTICS_APPCONTAINER;
    }
    if args.guard_cf {
        flags |= IMAGE_DLL_CHARACTERISTICS_GUARD_CF;
    }
    if args.ts_aware {
        flags |= IMAGE_DLL_CHARACTERISTICS_TERMINAL_SERVER_AWARE;
    }
    flags
}

fn write_dos_stub(buf: &mut [u8]) {
    // DOS loads the 64 bytes after the header at CS:0. Print a message
    // with int 21h/09h and exit with status 1 using int 21h/4ch.
    const PROGRAM: &[u8] = b"\x0e\x1f\xba\x0e\x00\xb4\x09\xcd\x21\xb8\x01\x4c\xcd\x21\
        This program requires Windows.\r\n$";
    buf.fill(0);
    buf[..2].copy_from_slice(b"MZ");
    write_ul16(&mut buf[2..], PE as u16); // bytes in the last page
    write_ul16(&mut buf[4..], 1); // pages
    write_ul16(&mut buf[8..], 4); // header size in paragraphs
    write_ul16(&mut buf[10..], 16); // reserve a 256-byte stack
    write_ul16(&mut buf[12..], 0xffff); // maximum extra paragraphs
    write_ul16(&mut buf[14..], 4); // SS
    write_ul16(&mut buf[16..], 256); // SP
    write_ul16(&mut buf[24..], 64); // relocation table offset
    write_ul32(&mut buf[60..], PE as u32); // e_lfanew
    buf[64..64 + PROGRAM.len()].copy_from_slice(PROGRAM);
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
    use mold_common::endian::{read_ul32, read_ul64};

    use super::*;

    #[test]
    fn image_headers() {
        let args = Args {
            section_align: 4096,
            file_align: 512,
            os_version: Some((6, 3)),
            subsystem_version: Some((6, 1)),
            version: (11, 5),
            timestamp: 777,
            dll: true,
            large_address_aware: true,
            dynamic_base: true,
            high_entropy_va: true,
            nx_compat: true,
            guard_cf: true,
            allow_isolation: true,
            allow_bind: true,
            ..Default::default()
        };
        let mut headers = Headers {
            machine: IMAGE_FILE_MACHINE_AMD64,
            image_base: 0x180000000,
            entry: 0x1010,
            subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
            image_size: 0x5000,
            headers_size: 1024,
            directories: [(0, 0); 16],
        };
        headers.directories[1] = (0x3020, 40);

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
        let mut buf = [0xcc; 1024];
        headers.write(&args, &sections, &mut buf);
        assert_eq!(&buf[..2], b"MZ");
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
        let end = header_size(sections.len()) as usize;
        assert_eq!(end, 552);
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
