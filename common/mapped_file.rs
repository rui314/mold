//! Input file access.
//!
//! Every input file is read once and kept in memory for the whole link,
//! because sections, symbol names and relocation tables of object files
//! are used until the output is written. Files are therefore leaked with a
//! `'static` lifetime rather than tracked with reference counts, which
//! keeps lifetimes out of every data structure that refers to file
//! contents.

use std::borrow::Cow;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::ops::Range;
#[cfg(not(windows))]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;

use crate::error::strerror;
use crate::fatal;
use crate::mem::leak;
use crate::parallel::SyncUnsafeCell;
use crate::path::clean_path;

/// All files opened during this link.
static FILE_POOL: Mutex<Vec<&'static MappedFile>> = Mutex::new(Vec::new());

/// The files that are memory-mapped, for [`drop_mappings`].
static MMAPPED_FILES: Mutex<Vec<&'static MappedFile>> = Mutex::new(Vec::new());
static READ_ONLY_MAPS: Mutex<Vec<&'static [u8]>> = Mutex::new(Vec::new());

/// The device and inode numbers of the memory-mapped files, for
/// [`is_mmapped`].
#[cfg(not(windows))]
static MMAPPED_INODES: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Returns all files opened during this link, sorted by name. Input
/// files are opened in parallel, so the order in which they were opened
/// changes from run to run.
pub fn file_pool() -> Vec<&'static MappedFile> {
    let mut files = FILE_POOL.lock().unwrap().clone();
    files.sort_by(|a, b| a.name.cmp(&b.name));
    files
}

/// Drops the page table entries of the mapped input files, in parallel.
/// This makes process exit faster, as the kernel otherwise reclaims them
/// in a single thread on exit. The files' contents stay in the page cache,
/// but the relocation records rewritten in place through these private
/// mappings are discarded, so this must be the last use of the input data.
pub fn drop_mappings() {
    let files = std::mem::take(&mut *MMAPPED_FILES.lock().unwrap());
    let maps = std::mem::take(&mut *READ_ONLY_MAPS.lock().unwrap());
    #[cfg(windows)]
    {
        // Leave private, possibly dirty ELF mappings alone. Trimming
        // those could cause writes to the paging file.
        let _ = files;
        drop_read_only_maps(&maps);
    }
    #[cfg(not(windows))]
    files.par_iter().map(|mf| mf.data()).chain(maps).for_each(|data| {
        // SAFETY: the range is a whole mapping of the file that lives for
        // the rest of the process; MADV_DONTNEED only discards the pages,
        // which are faulted in again if they are ever read.
        unsafe {
            libc::madvise(data.as_ptr() as *mut libc::c_void, data.len(), libc::MADV_DONTNEED)
        };
    });
}

#[cfg(windows)]
fn drop_read_only_maps(maps: &[&[u8]]) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualUnlock(addr: *const libc::c_void, size: usize) -> i32;
    }

    // Trimming the working set stops scaling at a few workers. On a
    // large Chrome DLL, going from 8 to 32 workers more than doubled
    // the CPU time for this step for a small saving in elapsed time.
    maps.par_chunks(maps.len().div_ceil(8).max(1)).for_each(|chunk| {
        for data in chunk {
            // SAFETY: each range is a complete, read-only mapping.
            // On unlocked pages VirtualUnlock trims the working set
            // and sets ERROR_NOT_LOCKED. The view remains valid.
            unsafe { VirtualUnlock(data.as_ptr().cast(), data.len()) };
        }
    });
}

/// Returns true if the file at `path` is memory-mapped as an input. Such a
/// file must not be written in place, because a private mapping reflects
/// changes to the file in the pages it has not copied yet.
#[cfg(not(windows))]
pub fn is_mmapped(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|m| MMAPPED_INODES.lock().unwrap().contains(&(m.dev(), m.ino())))
}

/// Output files are never written in place on Windows.
#[cfg(windows)]
pub fn is_mmapped(_path: &Path) -> bool {
    false
}

// Files up to this size are read into malloc'ed memory rather than
// mmap'ed. mmap(2) takes the process's address space lock, so with tens
// of thousands of input files, the calls serialize at a few microseconds
// each no matter how many threads make them. read(2) takes no such lock,
// but copying costs memory bandwidth in proportion to the file size, so
// large files are still mmap'ed. On a Chromium link, files below this
// threshold are 64% of the inputs by count but 16% by size.
//
// The buffers add up to hundreds of megabytes on such a link, so they
// need to be backed by huge pages; with 4 KiB pages, faulting them in
// costs more than the mmap calls did. mimalloc does that by default.
const READ_THRESHOLD: u64 = 32 * 1024;

/// Reads a small input into memory. A larger file is mapped by the
/// caller, read-only for Mach-O and COFF and privately writable for ELF.
fn read_small_file(file: &File, metadata: &Metadata, path: &Path) -> Option<&'static mut [u8]> {
    let size = metadata.len();
    if size == 0 {
        return Some(&mut []);
    }
    if size > READ_THRESHOLD || !metadata.is_file() {
        return None;
    }

    let mut buf = Vec::with_capacity(size as usize);
    file.take(size)
        .read_to_end(&mut buf)
        .unwrap_or_else(|e| fatal!("{}: read failed: {}", path.display(), strerror(&e)));
    if buf.len() as u64 != size {
        fatal!("{}: file is shorter than its reported size", path.display());
    }
    Some(Vec::leak(buf))
}

/// Read an input that the linker never modifies. On Windows a private
/// writable mapping would reserve commit space for a copy of every page
/// in the input, even if the linker only reads the symbol table.
pub fn read_contents(file: &File, metadata: &Metadata, path: &Path) -> &'static [u8] {
    if let Some(buf) = read_small_file(file, metadata, path) {
        return buf;
    }

    let len = isize::try_from(metadata.len())
        .unwrap_or_else(|_| fatal!("{}: file is too large to map", path.display()));
    let data = map_read_only(file, len as usize)
        .unwrap_or_else(|e| fatal!("{}: mmap failed: {}", path.display(), strerror(&e)));
    READ_ONLY_MAPS.lock().unwrap().push(data);
    data
}

#[cfg(not(windows))]
fn map_read_only(file: &File, len: usize) -> io::Result<&'static [u8]> {
    // SAFETY: the mapping outlives every reference. As in the ELF
    // linker, inputs are expected to stay unchanged during the link.
    let map = unsafe { memmap2::MmapOptions::new().len(len).map(file) }?;

    // We read the symbol table and section contents in separate passes.
    // Limiting read-ahead on macOS saved about 2 GiB of disk reads
    // when linking a debug build of Chromium.
    #[cfg(target_os = "macos")]
    let _ = map.advise(memmap2::Advice::Random);

    Ok(leak(map))
}

// memmap2 supports changing permissions and flushing a view later. On
// Windows this means probing for write and execute permissions and keeping
// a duplicate file handle per mapping until exit. We only read these views.
#[cfg(windows)]
fn map_read_only(file: &File, len: usize) -> io::Result<&'static [u8]> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::ptr;

    const PAGE_READONLY: u32 = 2;
    const FILE_MAP_READ: u32 = 4;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileMappingW(
            file: RawHandle,
            attributes: *const c_void,
            protect: u32,
            high: u32,
            low: u32,
            name: *const u16,
        ) -> RawHandle;
        fn MapViewOfFile(
            mapping: RawHandle,
            access: u32,
            high: u32,
            low: u32,
            len: usize,
        ) -> *const u8;
    }

    // SAFETY: file is open for reading. A zero maximum size maps the
    // current length of the file. read_small_file handled empty files.
    let handle = unsafe {
        CreateFileMappingW(file.as_raw_handle(), ptr::null(), PAGE_READONLY, 0, 0, ptr::null())
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: we own this new handle and map a read-only view at offset 0.
    let mapping = unsafe { OwnedHandle::from_raw_handle(handle) };
    let data = unsafe { MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_READ, 0, 0, len) };
    if data.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the view has len bytes and read_contents checked isize::MAX.
    // Closing either handle leaves the view valid until process exit.
    // As on Unix, input files must not change during the link.
    Ok(unsafe { std::slice::from_raw_parts(data, len) })
}

// MappedFile represents an input file that is either mmap'ed or read into
// memory. Either way, its contents are accessible through `data`.
#[derive(Debug)]
pub struct MappedFile {
    /// The path this file was opened by, which already has --chroot
    /// applied, or the member name for a slice of an archive.
    pub name: PathBuf,
    /// The contents, in an allocation that is deliberately leaked with the
    /// input file. The bytes are cells because the linker modifies private
    /// relocation records in place, as C++ mold does.
    pub data: &'static [SyncUnsafeCell<u8>],

    /// False if the file was found by searching library paths (`-l`),
    /// which affects how a shared library's soname defaults.
    pub given_fullpath: bool,

    /// The archive this file is a member of.
    pub parent: Option<&'static Self>,

    /// The thin archive this file is a member of.
    pub thin_parent: Option<&'static Self>,

    // For --dependency-file
    pub is_dependency: AtomicBool,
}

impl MappedFile {
    fn open_impl(path: &Path) -> io::Result<&'static Self> {
        let file = File::open(path)?;

        let display = path.display();
        let metadata =
            file.metadata().unwrap_or_else(|e| fatal!("{display}: fstat failed: {}", strerror(&e)));

        let mut is_mmapped = false;
        let data = if let Some(buf) = read_small_file(&file, &metadata, path) {
            SyncUnsafeCell::from_mut(buf)
        } else {
            // C++ mold maps inputs MAP_PRIVATE with write permission so it
            // can redirect ordinary relocation records in place without
            // changing the input file.
            //
            // SAFETY: the mapping is private and lives for the rest of the
            // process. Input files are not expected to change while the
            // linker runs.
            let map_len = usize::try_from(metadata.len())
                .unwrap_or_else(|_| fatal!("{display}: file is too large to map"));
            let map = unsafe { memmap2::MmapOptions::new().len(map_len).map_copy(&file) }
                .unwrap_or_else(|e| fatal!("{display}: mmap failed: {}", strerror(&e)));
            is_mmapped = true;
            SyncUnsafeCell::from_mut(Box::leak(Box::new(map)).as_mut())
        };

        let mf = leak(Self {
            name: path.to_path_buf(),
            data,
            given_fullpath: true,
            parent: None,
            thin_parent: None,
            is_dependency: AtomicBool::new(true),
        });
        FILE_POOL.lock().unwrap().push(mf);
        if is_mmapped {
            MMAPPED_FILES.lock().unwrap().push(mf);
            #[cfg(not(windows))]
            MMAPPED_INODES.lock().unwrap().push((metadata.dev(), metadata.ino()));
        }
        Ok(mf)
    }

    /// Opens a file, returning `None` if it doesn't exist.
    pub fn open(path: impl AsRef<Path>) -> Option<&'static Self> {
        let path = path.as_ref();
        match Self::open_impl(path) {
            Ok(mf) => Some(mf),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => fatal!("opening {} failed: {}", path.display(), strerror(&e)),
        }
    }

    /// Opens a file that must exist.
    pub fn must_open(path: impl AsRef<Path>) -> &'static Self {
        let path = path.as_ref();
        Self::open_impl(path)
            .unwrap_or_else(|e| fatal!("cannot open {}: {}", path.display(), strerror(&e)))
    }

    /// Returns a view of a member of this archive.
    pub fn slice(&'static self, name: PathBuf, start: usize, size: usize) -> &'static Self {
        let mf = leak(Self {
            name,
            data: &self.data[start..start + size],
            given_fullpath: true,
            parent: Some(self),
            thin_parent: None,
            is_dependency: AtomicBool::new(true),
        });
        FILE_POOL.lock().unwrap().push(mf);
        mf
    }

    /// Opens a member whose bytes are stored outside this thin archive.
    pub fn open_thin_member(&'static self, path: &Path) -> &'static Self {
        let member = Self::must_open(path);
        leak(Self {
            name: member.name.clone(),
            data: member.data,
            given_fullpath: true,
            parent: None,
            thin_parent: Some(self),
            is_dependency: AtomicBool::new(true),
        })
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub fn data(&self) -> &[u8] {
        // SAFETY: the only writes are to relocation ranges during exclusive
        // linker phases, which use no shared view of those ranges.
        unsafe { SyncUnsafeCell::as_slice(self.data) }
    }

    /// Returns a relocation range for modification.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to `range` while the slice is
    /// alive, and no shared reference to an overlapping range may be used
    /// during that time.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn data_mut(&self, range: Range<usize>) -> &mut [u8] {
        // SAFETY: guaranteed by the caller.
        unsafe { SyncUnsafeCell::as_mut_slice(&self.data[range]) }
    }

    /// The offset of this slice within its top-level archive file.
    pub fn offset(&self) -> usize {
        match self.parent {
            Some(parent) => {
                self.data.as_ptr() as usize - parent.data.as_ptr() as usize + parent.offset()
            }
            None => 0,
        }
    }

    // Returns a string that uniquely identifies a file that is possibly
    // in an archive.
    pub fn identifier(&self) -> std::ffi::OsString {
        if let Some(parent) = self.parent {
            // Archive members may have the same name, so use the file offset.
            let mut name = parent.name.as_os_str().to_os_string();
            name.push(format!(":{}", self.offset()));
            return name;
        }
        if let Some(parent) = self.thin_parent {
            // Thin archive members have unique filenames.
            let mut name = parent.name.as_os_str().to_os_string();
            name.push(":");
            name.push(&self.name);
            return name;
        }
        self.name.as_os_str().to_os_string()
    }

    pub fn is_dependency(&self) -> bool {
        self.is_dependency.load(Ordering::Relaxed)
    }

    pub fn set_dependency(&self, value: bool) {
        self.is_dependency.store(value, Ordering::Relaxed);
    }
}

pub fn apply_chroot<'a>(chroot: &Path, path: &'a Path) -> Cow<'a, Path> {
    if path.is_absolute() && !chroot.as_os_str().is_empty() {
        Cow::Owned(chroot.join(clean_path(path).strip_prefix("/").unwrap_or(path)))
    } else {
        Cow::Borrowed(path)
    }
}

/// Opens an input file, applying `--chroot` to absolute paths.
pub fn open_file(chroot: &Path, path: impl AsRef<Path>) -> Option<&'static MappedFile> {
    MappedFile::open(apply_chroot(chroot, path.as_ref()))
}

/// Opens an input file that must exist, applying `--chroot` to absolute paths.
pub fn must_open_file(chroot: &Path, path: impl AsRef<Path>) -> &'static MappedFile {
    let path = path.as_ref();
    MappedFile::open_impl(&apply_chroot(chroot, path))
        .unwrap_or_else(|e| fatal!("cannot open {}: {}", path.display(), strerror(&e)))
}
