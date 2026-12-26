//! The output file and helpers for writing to it from many threads.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::ops::Range;
#[cfg(not(windows))]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(not(windows))]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::Mutex;
use std::sync::OnceLock;
#[cfg(not(windows))]
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::{AtomicUsize, Ordering};

use memmap2::MmapMut;
#[cfg(not(windows))]
use memmap2::MmapOptions;

use crate::error::strerror;
use crate::fatal;

// Several outputs can be open together. A signal handler must be able
// to inspect them without locking, even while another thread opens or
// closes a file. Keep one small record per output for the life of the
// process, clearing its path and mapping when the file is closed.
struct OutputRecord {
    next: OnceLock<&'static OutputRecord>,
    #[cfg(windows)]
    path: Mutex<Option<PathBuf>>,
    #[cfg(not(windows))]
    path: AtomicPtr<libc::c_char>,
    #[cfg(not(windows))]
    start: AtomicUsize,
    #[cfg(not(windows))]
    end: AtomicUsize,
}

// Mach-O writes its output in place instead of using OutputFile. Use
// the first record for its path, followed by the other output files.
static FIRST: OutputRecord = OutputRecord::new();

impl OutputRecord {
    const fn new() -> Self {
        Self {
            next: OnceLock::new(),
            #[cfg(windows)]
            path: Mutex::new(None),
            #[cfg(not(windows))]
            path: AtomicPtr::new(std::ptr::null_mut()),
            #[cfg(not(windows))]
            start: AtomicUsize::new(0),
            #[cfg(not(windows))]
            end: AtomicUsize::new(0),
        }
    }

    fn register() -> &'static Self {
        let record = crate::mem::leak(Self::new());
        let mut last = &FIRST;
        while last.next.set(record).is_err() {
            last = last.next.get().unwrap();
        }
        record
    }

    fn set_path(&self, path: Option<&Path>) {
        #[cfg(not(windows))]
        {
            // Another thread's signal handler may still have the old
            // pointer. Keep published paths until process exit.
            let ptr = path.map_or(std::ptr::null_mut(), |path| {
                std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                    .expect("temporary path contains NUL")
                    .into_raw()
            });
            self.path.store(ptr, Ordering::Release);
        }
        #[cfg(windows)]
        {
            *self.path.lock().unwrap() = path.map(Path::to_path_buf);
        }
    }

    #[cfg(not(windows))]
    fn set_buffer_range(&self, start: usize, len: usize) {
        self.end.store(0, Ordering::SeqCst);
        self.start.store(start, Ordering::SeqCst);
        self.end.store(start + len, Ordering::SeqCst);
    }
}

fn outputs() -> impl Iterator<Item = &'static OutputRecord> {
    // OnceLock::get never waits, even if a signal interrupted register().
    std::iter::successors(Some(&FIRST), |file| file.next.get().copied())
}

/// Register the in-place output for removal on failure.
pub fn set_tmpfile(path: Option<&Path>) {
    FIRST.set_path(path);
}

#[cfg(not(windows))]
pub fn output_buffer_contains(addr: usize) -> bool {
    outputs().any(|file| {
        let start = file.start.load(Ordering::SeqCst);
        let end = file.end.load(Ordering::SeqCst);
        start != 0 && start <= addr && addr < end
    })
}

#[cfg(not(windows))]
fn open_options(mode: u32) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.mode(mode);
    options
}

#[cfg(windows)]
fn open_options(_mode: u32) -> OpenOptions {
    OpenOptions::new()
}

fn set_permissions(file: &File, perm: u32) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        file.set_permissions(std::fs::Permissions::from_mode(perm & !umask()))
    }

    #[cfg(windows)]
    {
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(perm & 0o200 == 0);
        file.set_permissions(permissions)
    }
}

/// Remove all partially written outputs.
pub fn cleanup() {
    for file in outputs() {
        #[cfg(not(windows))]
        {
            let path = file.path.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !path.is_null() {
                // SAFETY: path is a permanent NUL-terminated string.
                // unlink is async-signal-safe.
                unsafe { libc::unlink(path) };
            }
        }
        #[cfg(windows)]
        if let Ok(mut guard) = file.path.lock()
            && let Some(path) = guard.take()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

enum Storage {
    File {
        file: File,
        // Empty files and a locked file awaiting resize have no mapping.
        // A mapping may reserve more address space than the file's `len`.
        map: Option<MmapMut>,
        len: usize,
    },
    Memory(Vec<u8>),
}

/// An output file, either memory-mapped or buffered in memory.
pub struct OutputFile {
    record: &'static OutputRecord,
    path: PathBuf,
    tmp_path: Option<PathBuf>,
    storage: Storage,
    perm: u32,
}

/// Calling fallocate speeds up later linking passes on ext4 by taking disk
/// block allocation out of the page-fault handler. On tmpfs, it instead
/// makes things much slower: the kernel allocates and zeroes every page of
/// the range inside the syscall, on one thread, which takes ~1.8 s for a
/// 5 GiB file. btrfs doesn't compress data written to preallocated space,
/// so with compression enabled, much more data has to go to the disk.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn preallocate(file: &File, offset: u64, size: u64) {
    // SAFETY: fstatfs and fallocate only inspect and act on a valid open
    // descriptor; the statfs buffer is fully written before it is read.
    unsafe {
        let mut fs: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(file.as_raw_fd(), &raw mut fs) != 0
            || (fs.f_type != libc::TMPFS_MAGIC as _ && fs.f_type != libc::BTRFS_SUPER_MAGIC as _)
        {
            libc::fallocate(file.as_raw_fd(), 0, offset as libc::off_t, size as libc::off_t);
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn preallocate(_file: &File, _offset: u64, _size: u64) {}

/// Returns the length of the buffer that holds a file of the given size.
/// No Rust object can be larger than isize::MAX bytes, which limits the
/// output to 2 GiB on 32-bit hosts.
fn buffer_len(path: &Path, size: u64) -> usize {
    if isize::try_from(size).is_err() {
        fatal!("{}: output file is too large for this host: {size} bytes", path.display());
    }
    size as usize
}

fn map_file(file: &File, len: usize) -> io::Result<Option<MmapMut>> {
    if len == 0 {
        return Ok(None);
    }
    // We map the file with twice as much address space as its size, so
    // that extend() can grow the file into the mapping in place. Touching
    // the mapping beyond the end of the file is not allowed, but growing
    // the file with ftruncate makes the tail of the mapping accessible
    // without any further mmap call.
    //
    // SAFETY: the file is private to this process until it's closed.
    #[cfg(not(windows))]
    let map = unsafe { MmapOptions::new().len(len * 2).map_mut(file) }
        // If the address space is too tight, map just the file.
        .or_else(|_| unsafe { MmapMut::map_mut(file) });
    #[cfg(windows)]
    let map = unsafe { MmapMut::map_mut(file) };
    let mut map = map?;
    // Enable transparent huge pages for a memory-mapped output file
    // when the target provides the required advice.
    // Linking a Chromium debug build is ~20% faster with this madvise call.
    //
    // Without this, every 4 KiB page of the output takes its own
    // page fault when it is first written, and the faults of the
    // many copying threads serialize on the file's page cache. With
    // it, the kernel backs the mapping with large folios and the
    // number of faults drops by an order of magnitude.
    // SAFETY: the range is the mapping; the advice is only a hint.
    unsafe { crate::mem::madvise_hugepage(map.as_mut_ptr(), map.len()) };
    Ok(Some(map))
}

impl OutputFile {
    #[cfg(not(windows))]
    fn publish_output_buffer(&self) {
        match &self.storage {
            Storage::File { map: Some(map), len, .. } => {
                self.record.set_buffer_range(map.as_ptr() as usize, *len);
            }
            _ => self.record.set_buffer_range(0, 0),
        }
    }

    /// Opens an output file of the given size.
    ///
    /// A regular file is written through a memory mapping of a temporary
    /// file that is renamed into place on close, so that a failed link
    /// doesn't leave a truncated output behind and a running executable
    /// isn't modified underneath the kernel. Anything else, such as a
    /// device, a pipe or standard output, is assembled in memory and
    /// written out at the end. If `mmap` is false, a regular file is
    /// assembled in memory too and then written out to the temporary file.
    pub fn open(path: &Path, size: u64, perm: u32, overwrite_in_place: bool, mmap: bool) -> Self {
        let len = buffer_len(path, size);
        let record = OutputRecord::register();
        let is_special =
            path == Path::new("-") || std::fs::metadata(path).is_ok_and(|m| !m.is_file());
        if is_special {
            return Self {
                record,
                path: path.to_path_buf(),
                tmp_path: None,
                storage: Storage::Memory(vec![0; len]),
                perm,
            };
        }

        let dir = Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().unwrap_or_default());
        name.push(format!(".{}", std::process::id()));
        // Keep the usual .name.pid in diagnostics for the first output.
        // Subsequent opens need distinct names even for the same path
        // so that they cannot truncate a file that is already mapped.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        if n != 0 {
            name.push(format!("-{n}"));
        }
        let tmp = dir.join(name);

        if !mmap {
            return Self {
                record,
                path: path.to_path_buf(),
                tmp_path: Some(tmp),
                storage: Storage::Memory(vec![0; len]),
                perm,
            };
        }

        // Reuse an existing file if it exists and is writable because on
        // Linux, writing to an existing file is much faster than creating a
        // fresh file and writing to it. A file mapped as an input is not reused, as
        // the linker is still reading it.
        let reuse_existing = || -> Option<File> {
            if !overwrite_in_place
                || crate::mapped_file::is_mmapped(path)
                || std::fs::rename(path, &tmp).is_err()
            {
                return None;
            }
            match open_options(perm).read(true).write(true).create(true).open(&tmp) {
                Ok(file) => Some(file),
                Err(_) => {
                    let _ = std::fs::remove_file(&tmp);
                    None
                }
            }
        };
        let file = reuse_existing().unwrap_or_else(|| {
            open_options(perm)
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .unwrap_or_else(|e| fatal!("cannot open {}: {}", tmp.display(), strerror(&e)))
        });
        record.set_path(Some(&tmp));

        set_permissions(&file, perm)
            .unwrap_or_else(|e| fatal!("{}: fchmod failed: {}", tmp.display(), strerror(&e)));
        file.set_len(size)
            .unwrap_or_else(|e| fatal!("{}: ftruncate failed: {}", tmp.display(), strerror(&e)));
        preallocate(&file, 0, size);

        let map = map_file(&file, len)
            .unwrap_or_else(|e| fatal!("{}: mmap failed: {}", path.display(), strerror(&e)));
        let output = Self {
            record,
            path: path.to_path_buf(),
            tmp_path: Some(tmp),
            storage: Storage::File { file, map, len },
            perm,
        };
        #[cfg(not(windows))]
        output.publish_output_buffer();
        output
    }

    /// Opens a file that is written in place rather than renamed and holds an
    /// exclusive `flock`. This is used for a separate debug file that a
    /// debugger may wait on. The file is made unusable right away so that a
    /// stale one is not picked up by accident; [`Self::resize`] gives it its
    /// size.
    #[cfg(not(windows))]
    pub fn open_locked(path: &Path, perm: u32) -> Self {
        let mut file = open_options(perm)
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .unwrap_or_else(|e| fatal!("cannot open {}: {}", path.display(), strerror(&e)));
        // SAFETY: flock on a valid descriptor.
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        }
        // We may be overwriting an existing debug info file. We want to
        // make the file unusable so that gdb won't use it by accident until
        // it's ready.
        file.write_all(&[0; 256])
            .unwrap_or_else(|e| fatal!("{}: write failed: {}", path.display(), strerror(&e)));
        Self {
            record: OutputRecord::register(),
            path: path.to_path_buf(),
            tmp_path: None,
            storage: Storage::File { file, map: None, len: 0 },
            perm,
        }
    }

    #[cfg(windows)]
    pub fn open_locked(_path: &Path, _perm: u32) -> OutputFile {
        fatal!("LockingOutputFile is not supported on Windows");
    }

    /// Sets the size of a file opened with [`Self::open_locked`].
    pub fn resize(&mut self, size: u64) {
        let new_len = buffer_len(&self.path, size);
        let Storage::File { file, map, len } = &mut self.storage else {
            panic!("resizing an output file that isn't a file");
        };
        file.set_len(size).unwrap_or_else(|e| {
            fatal!("{}: ftruncate failed: {}", self.path.display(), strerror(&e))
        });
        *map = map_file(file, new_len)
            .unwrap_or_else(|e| fatal!("{}: mmap failed: {}", self.path.display(), strerror(&e)));
        *len = new_len;
        #[cfg(not(windows))]
        self.publish_output_buffer();
    }

    /// Whether the buffer is a mapping of the file rather than memory.
    pub fn is_mmapped(&self) -> bool {
        matches!(self.storage, Storage::File { map: Some(_), .. })
    }

    pub fn buf(&mut self) -> &mut [u8] {
        match &mut self.storage {
            Storage::File { map: Some(map), len, .. } => &mut map[..*len],
            Storage::File { map: None, .. } => &mut [],
            Storage::Memory(vec) => &mut vec[..],
        }
    }

    pub fn len(&self) -> usize {
        match &self.storage {
            Storage::File { len, .. } => *len,
            Storage::Memory(vec) => vec.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // Extend the file so the caller can fill the appended data through the tail
    // of the mapping. This is called at most once per output file, for
    // .gdb_index, whose size is not known until the other sections have been
    // written. The new space is zero-initialized, and the output buffer may
    // move.
    pub fn extend(&mut self, size: usize) {
        let new_len = buffer_len(&self.path, self.len() as u64 + size as u64);
        match &mut self.storage {
            Storage::Memory(vec) => vec.resize(new_len, 0),
            Storage::File { file, map, len } => {
                file.set_len(new_len as u64).unwrap_or_else(|e| {
                    fatal!("{}: ftruncate failed: {}", self.path.display(), strerror(&e))
                });
                // Allocate only the appended range. Reallocating the already
                // written prefix can flush dirty extents on filesystems such
                // as btrfs and serialize a large part of .gdb_index output.
                preallocate(file, *len as u64, size as u64);
                if map.as_ref().is_none_or(|map| new_len > map.len()) {
                    // The appended data does not fit in the existing mapping, so map
                    // the grown file again. Release the old mapping first, as the
                    // address space may be too tight for both. The data written
                    // through it stays in the file.
                    *map = None;
                    *map = map_file(file, new_len).unwrap_or_else(|e| {
                        fatal!("{}: mmap failed: {}", self.path.display(), strerror(&e))
                    });
                }
                *len = new_len;
            }
        }
        #[cfg(not(windows))]
        self.publish_output_buffer();
    }

    /// Finishes writing and moves the file into place. The mapping is
    /// released without waiting for the data to reach the disk.
    pub fn close(self) {
        #[cfg(not(windows))]
        self.record.set_buffer_range(0, 0);
        // Hold the file (and any lock) through publication of the output.
        let _file = match self.storage {
            Storage::File { file, map, .. } => {
                drop(map);
                Some(file)
            }
            Storage::Memory(vec) => {
                if self.path == Path::new("-") {
                    let mut stdout = std::io::stdout().lock();
                    stdout
                        .write_all(&vec)
                        .and_then(|()| stdout.flush())
                        .unwrap_or_else(|e| fatal!("write failed: {}", strerror(&e)));
                    // Close the descriptor too: the parent process may
                    // already have exited, and a program that then runs
                    // the output would fail with ETXTBSY while this
                    // process still holds it open for writing.
                    // SAFETY: nothing else writes to stdout after this.
                    #[cfg(not(windows))]
                    unsafe {
                        libc::close(libc::STDOUT_FILENO);
                    }
                    return;
                }
                // A regular file is written to the temporary file, which is
                // renamed below.
                let dest = self.tmp_path.as_deref().unwrap_or(&self.path);
                self.record.set_path(self.tmp_path.as_deref());
                let mut file = open_options(self.perm)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(dest)
                    .unwrap_or_else(|e| fatal!("cannot open {}: {}", dest.display(), strerror(&e)));
                file.write_all(&vec).unwrap_or_else(|e| {
                    fatal!("{}: write failed: {}", dest.display(), strerror(&e))
                });
                None
            }
        };
        if let Some(tmp) = self.tmp_path {
            // If an output file already exists, open it and then remove it.
            // This is the fastest way to unlink a file, as it does not make the
            // system immediately release disk blocks occupied by the file.
            // The descriptor is kept until the process exits.
            if let Ok(old) = File::open(&self.path) {
                let _ = std::fs::remove_file(&self.path);
                std::mem::forget(old);
            }
            std::fs::rename(&tmp, &self.path).unwrap_or_else(|e| {
                fatal!(
                    "cannot rename {} to {}: {}",
                    tmp.display(),
                    self.path.display(),
                    strerror(&e)
                )
            });
            self.record.set_path(None);
        }
    }
}

#[cfg(not(windows))]
fn umask() -> u32 {
    // SAFETY: umask is thread-safe in the sense that it just swaps a
    // process-wide value; restoring it immediately keeps it unchanged.
    unsafe {
        let mask = libc::umask(0);
        libc::umask(mask);
        mask as u32
    }
}

/// Splits a buffer into consecutive slices at the given ascending
/// offsets. The first slice starts at `offsets[0]`; bytes before it are
/// not returned. The last slice extends to the end of the buffer.
pub fn split_at_offsets<'a, T>(buf: &'a mut [T], offsets: &[u64]) -> Vec<&'a mut [T]> {
    let mut slices = Vec::with_capacity(offsets.len());
    let mut rest = buf;
    let mut pos = 0usize;
    for (i, &start) in offsets.iter().enumerate() {
        let start = start as usize;
        let end = offsets.get(i + 1).map_or(rest.len() + pos, |&e| e as usize);
        debug_assert!(pos <= start && start <= end);
        rest.split_off_mut(..start - pos).unwrap();
        let slice = rest.split_off_mut(..end - start).unwrap();
        slices.push(slice);

        pos = end;
    }
    slices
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

#[cfg(test)]
mod tests {
    use super::*;

    // Run these checks together because cleanup affects the whole process.
    #[test]
    fn tracks_outputs() {
        #[cfg(not(windows))]
        tracks_output_buffer_addresses();

        let dir = std::env::temp_dir().join(format!("mold-outputs-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        let c = dir.join("c");
        std::fs::write(&b, b"old").unwrap();
        let mut first = OutputFile::open(&a, 4, 0o600, false, true);
        let mut second = OutputFile::open(&b, 4, 0o600, false, true);
        first.buf().copy_from_slice(b"done");
        second.buf().copy_from_slice(b"work");
        #[cfg(not(windows))]
        let (x, y) = (first.buf().as_ptr() as usize, second.buf().as_ptr() as usize);
        #[cfg(not(windows))]
        assert!(output_buffer_contains(x) && output_buffer_contains(y));

        // Closing either file must leave the other registered.
        first.close();
        #[cfg(not(windows))]
        assert!(!output_buffer_contains(x) && output_buffer_contains(y));
        let third = OutputFile::open(&c, 4, 0o600, false, true);
        let another = OutputFile::open(&c, 1, 0o600, false, true);
        let tmp_b = second.tmp_path.clone().unwrap();
        let tmp_c = third.tmp_path.clone().unwrap();
        let tmp_other = another.tmp_path.clone().unwrap();
        assert_ne!(tmp_c, tmp_other);
        assert_eq!(std::fs::metadata(&tmp_c).unwrap().len(), 4);
        assert!(tmp_b.exists() && tmp_other.exists());
        cleanup();
        drop((second, third, another));
        assert!(!tmp_b.exists() && !tmp_c.exists() && !tmp_other.exists());
        assert_eq!(std::fs::read(a).unwrap(), b"done");
        assert_eq!(std::fs::read(b).unwrap(), b"old");
        assert!(!c.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(windows))]
    fn tracks_output_buffer_addresses() {
        FIRST.set_buffer_range(0x1000, 0x100);
        assert!(!output_buffer_contains(0x0fff));
        assert!(output_buffer_contains(0x1000));
        assert!(output_buffer_contains(0x10ff));
        assert!(!output_buffer_contains(0x1100));
        FIRST.set_buffer_range(0, 0);

        let path = std::env::temp_dir().join(format!("mold-output-{}", std::process::id()));
        let mut file = OutputFile::open(&path, 8192, 0o600, true, true);
        let start = file.buf().as_ptr() as usize;
        assert!(output_buffer_contains(start));
        assert!(output_buffer_contains(start + 8191));
        assert!(!output_buffer_contains(start + 8192));
        file.close();
        assert!(!output_buffer_contains(start));

        // Cover empty regular files, remapping on growth, buffering in
        // memory, and the locked staging state used by separate debug
        // output. Keep this in the same test because output publication
        // uses process-global state.
        for mmap in [true, false] {
            for initial in [0, 8] {
                let mut file = OutputFile::open(&path, initial, 0o600, true, mmap);
                file.buf().fill(7);
                file.extend(65536);
                assert!(file.buf()[..initial as usize].iter().all(|&b| b == 7));
                assert!(file.buf()[initial as usize..].iter().all(|&b| b == 0));
                file.close();
                let contents = std::fs::read(&path).unwrap();
                assert_eq!(contents.len() as u64, initial + 65536);
                assert!(contents[..initial as usize].iter().all(|&b| b == 7));
            }
        }
        let mut file = OutputFile::open_locked(&path, 0o600);
        assert!(file.buf().is_empty());
        file.resize(0);
        assert!(!file.is_mmapped());
        file.resize(4);
        file.buf().copy_from_slice(b"test");
        file.close();
        assert_eq!(std::fs::read(&path).unwrap(), b"test");
        std::fs::remove_file(path).unwrap();
    }
}
