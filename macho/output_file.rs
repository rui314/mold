//! Build the image in memory and write it once the signature is final.
//! On macOS, writing an executable through a shared mapping can cause
//! the kernel to reject its ad-hoc signature at exec time, even when
//! codesign verifies the file on disk.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::Range;
use std::path::Path;

use mold_common::error::strerror;
use mold_common::fatal;
use mold_common::output_file::set_tmpfile;

pub struct OutputFile<'a> {
    path: &'a Path,
    file: File,
}

impl<'a> OutputFile<'a> {
    pub fn open(path: &'a Path, mode: u32, len: usize) -> Self {
        // Use a fresh file so the kernel cannot reuse a cached code
        // signature for an older executable. Write character devices
        // and files we cannot remove in place.
        if !is_char_device(path) {
            let _ = std::fs::remove_file(path);
        }
        let created = std::fs::symlink_metadata(path).is_err();
        let file = open_options(mode)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap_or_else(|e| fatal!("cannot open {}: {}", path.display(), strerror(&e)));

        // Only remove a file we created if the link fails.
        if created {
            set_tmpfile(Some(path));
        }
        if let Err(e) = file.set_len(len as u64) {
            fatal!("cannot set the size of {}: {}", path.display(), strerror(&e));
        }
        Self { path, file }
    }

    pub fn write(mut self, buf: &[u8]) {
        if let Err(e) = self.file.write_all(buf) {
            fatal!("cannot write {}: {}", self.path.display(), strerror(&e));
        }
        set_tmpfile(None);
    }
}

#[cfg(not(windows))]
fn is_char_device(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_char_device())
}

#[cfg(windows)]
fn is_char_device(_path: &Path) -> bool {
    false
}

#[cfg(not(windows))]
fn open_options(mode: u32) -> OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.mode(mode);
    options
}

#[cfg(windows)]
fn open_options(_mode: u32) -> OpenOptions {
    OpenOptions::new()
}

/// Returns the length of the buffer that holds a file of the given size.
/// No Rust object can be larger than isize::MAX bytes, which limits the
/// output to 2 GiB on 32-bit hosts.
pub fn buffer_len(path: &Path, size: u64) -> usize {
    if isize::try_from(size).is_err() {
        fatal!("{}: output file is too large for this host: {size} bytes", path.display());
    }
    size as usize
}

/// Borrows several disjoint ranges of a buffer mutably at once.
pub fn split_ranges<'a>(buf: &'a mut [u8], ranges: &[Range<u64>]) -> Vec<&'a mut [u8]> {
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|&i| ranges[i].start);

    let mut result: Vec<Option<&'a mut [u8]>> = (0..ranges.len()).map(|_| None).collect();
    let mut rest = buf;
    let mut pos = 0u64;
    for i in order {
        let r = &ranges[i];
        assert!(r.start >= pos, "overlapping output ranges");
        rest.split_off_mut(..(r.start - pos) as usize).unwrap();
        let slice = rest.split_off_mut(..(r.end - r.start) as usize).unwrap();
        result[i] = Some(slice);

        pos = r.end;
    }
    result.into_iter().map(|s| s.unwrap()).collect()
}
