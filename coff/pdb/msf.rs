//! MSF 7.0, the paged file format containing a PDB's streams.
//!
//! Page zero contains the header. It points to one page (always page 3
//! here) of page numbers locating the directory. The directory contains
//! the stream count and sizes, then each stream's page numbers in order.
//! Two free page maps are interleaved with this data.

use std::path::Path;

use mold_common::endian::read_ul32;
use mold_common::output_file::OutputFile;
use rayon::prelude::*;

use super::WriteBytes;

const MAGIC: &[u8; 32] = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0";

struct Layout {
    page_size: usize,
    pages: usize,
}

fn layout(streams: &[Vec<u8>], requested: Option<u32>) -> Result<Layout, String> {
    if streams.len() > u16::MAX as usize {
        return Err("too many PDB streams".into());
    }
    if streams.iter().any(|s| s.len() >= u32::MAX as usize) {
        return Err("PDB stream exceeds 4 GiB".into());
    }

    // Use 4 KiB pages by default. The directory's page numbers have
    // to fit in a single page. Large PDBs may need a larger page size.
    let sizes = [4096, 8192, 16384, 32768];
    let options = if let Some(size) = requested.as_ref() {
        if !size.is_power_of_two() || !(512..=32768).contains(size) {
            return Err(format!("invalid PDB page size: {size}"));
        }
        std::slice::from_ref(size)
    } else {
        &sizes[..]
    };
    for &page_size in options {
        let page_size = page_size as usize;
        let data_pages: usize = streams.iter().map(|s| s.len().div_ceil(page_size)).sum();
        let dir_pages = (1 + streams.len() + data_pages).div_ceil(page_size / 4);
        if dir_pages * 4 > page_size {
            continue;
        }

        // The page map (page 3), all the data, then the directory. Reserve
        // two pages for every page_size pages, starting at page one.
        let used = 1 + data_pages + dir_pages;
        let pages = 1 + used + 2 * used.div_ceil(page_size - 2);
        if pages < 1 << 20 && (pages as u64) * (page_size as u64) <= isize::MAX as u64 {
            return Ok(Layout { page_size, pages });
        }
    }
    Err("PDB too large for the MSF directory".into())
}

pub(super) fn write(
    path: &Path,
    streams: &[Vec<u8>],
    requested: Option<u32>,
) -> Result<(), String> {
    let Layout { page_size, pages } = layout(streams, requested)?;
    let mut output = OutputFile::open(path, (pages * page_size) as u64, 0o666, false, true);
    fill(output.buf(), streams, page_size);
    output.close();
    Ok(())
}

// Assign a range of pages and append their numbers to the given map.
// A page's contents are borrowed until all the streams are ready to copy.
fn assign<'a>(pages: &mut Vec<&'a [u8]>, map: &mut Vec<u8>, stream: &'a [u8], page_size: usize) {
    for chunk in stream.chunks(page_size) {
        if pages.len() % page_size == 1 {
            pages.extend([&[][..], &[][..]]);
        }
        map.u32(pages.len() as u32);
        pages.push(chunk);
    }
}

fn fill(out: &mut [u8], streams: &[Vec<u8>], page_size: usize) {
    let mut pages: Vec<&[u8]> = Vec::with_capacity(out.len() / page_size);
    pages.resize(4, &[]);
    let mut dir = Vec::with_capacity((1 + streams.len() + pages.capacity()) * 4);
    dir.u32(streams.len() as u32);
    for s in streams {
        dir.u32(s.len() as u32);
    }
    for s in streams {
        assign(&mut pages, &mut dir, s, page_size);
    }
    let mut map = Vec::new();
    assign(&mut pages, &mut map, &dir, page_size);
    pages[3] = &map;

    let count = pages.len();
    assert_eq!(out.len(), count * page_size);
    let mut header = MAGIC.to_vec();
    header.u32(page_size as u32);
    header.u32(2); // active free page map
    header.u32(count as u32);
    header.u32(dir.len() as u32);
    header.u32(0);
    header.u32(3); // directory map
    pages[0] = &header;

    out.par_chunks_mut(page_size).zip(pages).enumerate().for_each(|(i, (dst, src))| {
        match i % page_size {
            1 => dst.fill(0xff), // inactive map
            2 => {
                // Each map page describes page_size * 8 pages, and
                // comes every page_size pages. Unused bits are set.
                let used = count.saturating_sub((i / page_size) * page_size * 8);
                if used < page_size * 8 {
                    dst[used / 8..].fill(0xff);
                    dst[used / 8] <<= used % 8;
                }
            }
            _ => dst[..src.len()].copy_from_slice(src),
        }
    });
}

/// Extracts a stream from an external type server PDB. Unlike our own
/// output, its stream and directory pages need not be in file order.
pub(super) fn read_stream(data: &[u8], index: u32) -> Result<Vec<u8>, String> {
    if data.len() < 56 || !data.starts_with(MAGIC) {
        return Err("not a PDB in MSF 7.0 format".into());
    }
    let size = read_ul32(&data[32..]) as usize;
    let pages = read_ul32(&data[40..]) as usize;
    let dir_len = read_ul32(&data[44..]) as usize;
    let map_page = read_ul32(&data[52..]) as usize;
    if !size.is_power_of_two()
        || !(512..=32768).contains(&size)
        || pages > data.len() / size
        || map_page >= pages
        || dir_len < 4
        || !dir_len.is_multiple_of(4)
        || dir_len > size * (size / 4)
    {
        return Err("invalid MSF header".into());
    }
    let unpack = |map: &[u8], len: usize| -> Result<Vec<u8>, String> {
        let n = len.div_ceil(size);
        if n > pages || n > map.len() / 4 {
            return Err("invalid MSF stream size".into());
        }
        let mut out = Vec::with_capacity(len);
        for entry in map[..n * 4].as_chunks::<4>().0 {
            let page = read_ul32(entry) as usize;
            if page >= pages {
                return Err("invalid MSF page index".into());
            }
            let start = page * size;
            out.extend_from_slice(&data[start..start + size.min(len - out.len())]);
        }
        Ok(out)
    };
    let dir = unpack(&data[map_page * size..], dir_len)?;
    let num = read_ul32(&dir) as usize;
    let index = index as usize;
    if index >= num || num > (dir_len - 4) / 4 {
        return Err(format!("missing PDB stream {index}"));
    }
    let mut map = &dir[4 + num * 4..];
    for (i, entry) in dir[4..4 + num * 4].as_chunks::<4>().0.iter().enumerate() {
        let len = read_ul32(entry);
        if i == index {
            if len == u32::MAX {
                return Err(format!("missing PDB stream {index}"));
            }
            return unpack(map, len as usize);
        }
        if len != u32::MAX {
            let skip = (len as usize).div_ceil(size) * 4;
            map = map.get(skip..).ok_or("truncated MSF directory")?;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_common::endian::write_ul32;

    #[test]
    fn streams_crossing_page_maps() {
        let streams = [vec![], vec![7; 123], vec![0xab; 512 * 512 * 8], vec![1, 2, 3]];
        let Layout { page_size, pages } = layout(&streams, Some(512)).unwrap();
        let mut bytes = vec![0; page_size * pages];
        fill(&mut bytes, &streams, page_size);
        for (i, stream) in streams.iter().enumerate() {
            assert_eq!(&read_stream(&bytes, i as u32).unwrap(), stream);
        }
        // The first active map is full. Only the low bits of the
        // second map are occupied. The inactive maps remain unused.
        assert!(bytes[2 * page_size..3 * page_size].iter().all(|&b| b == 0));
        assert_eq!(bytes[(page_size + 1) * page_size], 0xff);
        let second = (page_size + 2) * page_size;
        let used = pages - page_size * 8;
        assert!(bytes[second..second + used / 8].iter().all(|&b| b == 0));
        assert_eq!(bytes[second + used / 8], 0xff << (used % 8));
        assert_eq!(bytes[(page_size * 2 + 2) * page_size], 0xff);
    }

    #[test]
    fn directory_must_fit_in_one_map() {
        // Even zero-sized streams need a directory entry.
        let streams = vec![Vec::new(); 128 * 128];
        assert!(layout(&streams, Some(512)).is_err());
        assert!(layout(&streams, Some(1536)).is_err());
        assert_eq!(layout(&streams, None).unwrap().page_size, 4096);
        assert_eq!(layout(&streams, Some(16384)).unwrap().page_size, 16384);
    }

    #[test]
    fn reject_damaged_directory() {
        let streams = [vec![1, 2, 3]];
        let Layout { page_size, pages } = layout(&streams, None).unwrap();
        let mut bytes = vec![0; page_size * pages];
        fill(&mut bytes, &streams, page_size);
        assert!(read_stream(&bytes, 1).is_err());
        assert!(read_stream(&bytes[..bytes.len() - 1], 0).is_err());
        let dir = read_ul32(&bytes[page_size * 3..]) as usize * page_size;
        write_ul32(&mut bytes[dir + 4..], u32::MAX);
        assert!(read_stream(&bytes, 0).is_err());
    }
}
