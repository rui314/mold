//! MSF 7.0, the paged file format containing a PDB's streams.
//!
//! Page zero contains the header. It points to one page (always page 3
//! here) of page numbers locating the directory. The directory contains
//! the stream count and sizes, then each stream's page numbers in order.
//! Two free page maps are interleaved with this data.
//!
//! The directory gives the reader random access to a stream even if its
//! pages are scattered around the file. Incremental linkers make use of
//! this freedom. Since we always create a new file, we can keep the pages
//! for each stream together and copy the streams independently.
//!
//! MSF records the length of a stream in a 32-bit field. The whole file
//! can be much larger. A PDB with 4096-byte pages can grow to almost 4 GiB,
//! and doubling the page size doubles that limit, up to 32 GiB.

use std::path::Path;

use mold_common::endian::read_ul32;
use mold_common::output_file::{OutputFile, split_at_offsets};
use mold_common::perf::Timer;
use rayon::prelude::*;

use super::WriteBytes;

const MAGIC: &[u8; 32] = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0";

pub(super) struct Layout {
    pub page_size: usize,
    pages: usize,
}

fn layout(lengths: &[usize], requested: Option<u32>) -> Result<Layout, String> {
    if lengths.len() > u16::MAX as usize {
        return Err("too many PDB streams".into());
    }
    // The value 0xffffffff marks a stream that does not exist.
    if let Some(i) = lengths.iter().position(|&len| len >= u32::MAX as usize) {
        return Err(format!("PDB stream {i} is too large ({} bytes)", lengths[i]));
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
        // The directory uses one u32 for the number of streams, one
        // per stream for its size, then one per data page for its location.
        let data_pages: usize = lengths.iter().map(|len| len.div_ceil(page_size)).sum();
        let dir_pages = (1 + lengths.len() + data_pages).div_ceil(page_size / 4);
        if dir_pages * 4 > page_size {
            continue;
        }

        // The page map (page 3), all the data, then the directory. Reserve
        // two pages for every page_size pages, starting at page one.
        let used = 1 + data_pages + dir_pages;
        let pages = 1 + used + 2 * used.div_ceil(page_size - 2);
        // MSVC readers support fewer than 2^20 pages at the standard
        // page sizes. On a 32-bit host we may run out of address space first.
        if pages < 1 << 20 && (pages as u64) * (page_size as u64) <= isize::MAX as u64 {
            return Ok(Layout { page_size, pages });
        }
    }
    if let Some(size) = requested
        && size < 32768
    {
        return Err(format!("PDB too large for {size}-byte pages, try /pdbpagesize:{}", size * 2));
    }
    Err("PDB too large for the MSF directory".into())
}

pub(super) fn plan(streams: &[Vec<u8>], requested: Option<u32>) -> Result<Layout, String> {
    let lengths: Vec<_> = streams.iter().map(Vec::len).collect();
    layout(&lengths, requested)
}

pub(super) fn write(path: &Path, streams: Vec<Vec<u8>>, layout: Layout, timer: &Timer) {
    let Layout { page_size, pages } = layout;
    let t = timer.child("open_file");
    let mut output = OutputFile::open(path, (pages * page_size) as u64, 0o666, false, true);
    drop(t);
    let t = timer.child("copy_streams");
    fill(output.buf(), streams, page_size);
    drop(t);
    let _t = timer.child("close_file");
    output.close();
}

// Append this stream's physical page numbers to the directory. The first
// two pages of each page_size-page interval starting at page one belong
// to the free page maps. They are reserved even in intervals where the
// maps are unused.
fn assign(next: &mut usize, size: usize, page_size: usize, map: &mut Vec<u8>) -> u64 {
    let offset = *next * page_size;
    for _ in 0..size.div_ceil(page_size) {
        if *next % page_size == 1 {
            *next += 2;
        }
        map.u32(*next as u32);
        *next += 1;
    }
    offset as u64
}

// The stream occupies one contiguous region of the file except for any
// intervening free page maps. Copy a run of ordinary pages at a time.
fn copy_stream(mut dst: &mut [u8], mut src: &[u8], mut page: usize, page_size: usize) {
    while !src.is_empty() {
        if page % page_size == 1 {
            dst = &mut dst[2 * page_size..];
            page += 2;
        }
        let pages = page_size - (page - 1) % page_size;
        let len = src.len().min(pages * page_size);
        let from = src.split_off(..len).unwrap();
        let to = dst.split_off_mut(..len).unwrap();

        // Most modules are small and we already process them in parallel.
        // A few streams such as TPI and IPI can each be several GiB.
        if len < 4 << 20 {
            to.copy_from_slice(from);
        } else {
            to.par_chunks_mut(256 << 10)
                .zip(from.par_chunks(256 << 10))
                .for_each(|(out, bytes)| out.copy_from_slice(bytes));
        }
        page += pages;
    }
}

fn fill(out: &mut [u8], mut streams: Vec<Vec<u8>>, page_size: usize) {
    let count = out.len() / page_size;
    let mut dir = Vec::with_capacity((1 + streams.len() + count) * 4);
    dir.u32(streams.len() as u32);
    for s in &streams {
        dir.u32(s.len() as u32);
    }

    // The directory describes each stream. It is itself a stream, whose
    // page numbers go in a separate map on page 3. It has no entry in
    // the directory it describes.
    let mut next = 4;
    let mut offsets = Vec::with_capacity(streams.len() + 1);
    for s in &streams {
        offsets.push(assign(&mut next, s.len(), page_size, &mut dir));
    }
    let mut map = Vec::new();
    offsets.push(assign(&mut next, dir.len(), page_size, &mut map));
    assert_eq!(next, count);
    out[3 * page_size..][..map.len()].copy_from_slice(&map);

    let mut header = MAGIC.to_vec();
    header.u32(page_size as u32);
    header.u32(2); // active free page map
    header.u32(count as u32);
    header.u32(dir.len() as u32);
    header.u32(0);
    header.u32(3); // directory map
    out[..header.len()].copy_from_slice(&header);

    // Both copies occur every page_size pages. One free page map page
    // contains page_size * 8 bits, so only the first eighth of the map
    // pages are needed. Each allocated page is represented by a zero bit.
    for (i, page) in (1..count).step_by(page_size).enumerate() {
        let (inactive, active) = out[page * page_size..][..2 * page_size].split_at_mut(page_size);
        inactive.fill(0xff);
        let used = count.saturating_sub(i * page_size * 8);
        if used < page_size * 8 {
            active[used / 8..].fill(0xff);
            active[used / 8] <<= used % 8;
        }
    }

    // Consume each stream as we copy it to the memory-mapped file.
    // This lets the allocator reclaim the module buffers while workers
    // are still faulting in the pages of a large output file.
    streams.push(dir);
    let regions = split_at_offsets(out, &offsets);
    regions.into_par_iter().zip(streams).zip(offsets).for_each(|((dst, src), start)| {
        copy_stream(dst, &src, start as usize / page_size, page_size);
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
        let lengths = streams.each_ref().map(Vec::len);
        let Layout { page_size, pages } = layout(&lengths, Some(512)).unwrap();
        let mut bytes = vec![0; page_size * pages];
        fill(&mut bytes, streams.to_vec(), page_size);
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
        let lengths = vec![0; 128 * 128];
        assert!(layout(&lengths, Some(512)).is_err());
        assert!(layout(&lengths, Some(1536)).is_err());
        assert_eq!(layout(&lengths, None).unwrap().page_size, 4096);
        assert_eq!(layout(&lengths, Some(16384)).unwrap().page_size, 16384);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn large_pdb_page_sizes() {
        // Exercise the limits without allocating multi-gigabyte buffers.
        let gib = 1 << 30;
        for (count, size) in [(3, 4096), (4, 8192), (8, 16384), (16, 32768)] {
            assert_eq!(layout(&vec![gib; count], None).unwrap().page_size, size);
        }
        assert!(layout(&[gib; 8], Some(8192)).is_err());
        assert!(layout(&[gib; 32], None).is_err());
        assert!(layout(&[4 * gib - 1], None).is_err());
    }

    #[test]
    fn reject_damaged_directory() {
        let streams = [vec![1, 2, 3]];
        let Layout { page_size, pages } = layout(&[3], None).unwrap();
        let mut bytes = vec![0; page_size * pages];
        fill(&mut bytes, streams.to_vec(), page_size);
        assert!(read_stream(&bytes, 1).is_err());
        assert!(read_stream(&bytes[..bytes.len() - 1], 0).is_err());
        let dir = read_ul32(&bytes[page_size * 3..]) as usize * page_size;
        write_ul32(&mut bytes[dir + 4..], u32::MAX);
        assert!(read_stream(&bytes, 0).is_err());
    }
}
