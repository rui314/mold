//! Input file access.
//!
//! Every input file is read once and kept in memory for the whole link,
//! because sections, symbol names and relocation tables of object files
//! are used until the output is written. Files are therefore leaked with a
//! `'static` lifetime rather than tracked with reference counts, which
//! keeps lifetimes out of every data structure that refers to file
//! contents.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use hashbrown::HashMap;
use rayon::prelude::*;

use mold_common::archive_file::members;
use mold_common::bytes::os_str;
use mold_common::error::strerror;
use mold_common::fatal;
use mold_common::mapped_file::read_small_file;
use mold_common::mem::{leak, leak_bytes};

/// Opens are memoized by path: a file named twice (a library on the
/// command line and in an auto-link option, an archive listed
/// repeatedly) gets one mapping. Keep the exact spelling for traces
/// and debug info even when two threads open equivalent paths.
type Files = HashMap<&'static OsStr, &'static MappedFile>;
static FILE_CACHE: LazyLock<Mutex<Files>> = LazyLock::new(Mutex::default);

/// The files actually opened, including external members of thin archives.
pub fn files() -> Vec<&'static MappedFile> {
    FILE_CACHE.lock().unwrap().values().copied().collect()
}

/// Keep option files such as -filelist in the same cache for --repro.
pub fn read(path: &Path) -> io::Result<&'static [u8]> {
    MappedFile::open_impl(path, true).map(MappedFile::data)
}

/// The contents of the files opened so far, by file_id: a file reached
/// by another path shares them, and so do the caches keyed by data
/// address. An SDK framework's stub is reached by two: `-framework
/// Foundation` finds Foundation.framework/Foundation.tbd, a symbolic
/// link to the Versions/C/Foundation.tbd that a re-exported install
/// name finds, and tapi::parse_cached parses the 6 MB file once. A file
/// is read by the first to open it while those opening it by another
/// path wait.
type Contents = HashMap<FileId, &'static OnceLock<&'static [u8]>>;
static CONTENTS: LazyLock<Mutex<Contents>> = LazyLock::new(Mutex::default);

/// A file is known by its device and inode, size and modification time
/// (the inode of a file deleted since may be another's).
#[cfg(not(windows))]
type FileId = (u64, u64, u64, i64, i64);

#[cfg(not(windows))]
fn file_id(_path: &Path, md: &Metadata) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    Ok((md.dev(), md.ino(), md.size(), md.mtime(), md.mtime_nsec()))
}

/// std gives no file IDs on Windows, so a file is known by its path with
/// symbolic links resolved.
#[cfg(windows)]
type FileId = PathBuf;

#[cfg(windows)]
fn file_id(path: &Path, _md: &Metadata) -> io::Result<FileId> {
    std::fs::canonicalize(path)
}

/// The contents of an open file, read or mapped.
fn read_contents(file: &File, metadata: &Metadata, path: &Path) -> &'static [u8] {
    if let Some(buf) = read_small_file(file, metadata, path) {
        return buf;
    }

    let len = usize::try_from(metadata.len())
        .unwrap_or_else(|_| fatal!("{}: file is too large to map", path.display()));
    // SAFETY: the mapping outlives every reference. As in the ELF
    // linker, inputs are expected to stay unchanged during the link.
    let map = unsafe { memmap2::MmapOptions::new().len(len).map(file) }
        .unwrap_or_else(|e| fatal!("{}: mmap failed: {}", path.display(), strerror(&e)));

    // We read the symbol table and section contents in separate passes.
    // Limiting read-ahead on macOS saved about 2 GiB of disk reads
    // when linking a debug build of Chromium.
    #[cfg(target_os = "macos")]
    let _ = map.advise(memmap2::Advice::Random);

    leak(map)
}

// MappedFile represents an input file that is either mmap'ed or read into
// memory. Either way, its contents are accessible through `data()`.
#[derive(Debug)]
pub struct MappedFile {
    pub name: PathBuf,
    /// The bytes, deliberately leaked with the input file.
    pub(crate) data: &'static [u8],
    /// The archive this file is a member of.
    pub parent: Option<&'static Self>,
    /// A thin archive stores the path of an external object. The
    /// debugger and the build system need the file itself.
    pub thin_member: Option<&'static Self>,
    /// Modification time for the N_OSO debug note. Zero for objects
    /// that only exist in memory.
    pub mtime: u64,
}

/// Seconds since the Unix epoch, as recorded in the debug map.
pub fn modification_time(metadata: &Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

impl MappedFile {
    pub fn from_bytes(name: PathBuf, data: &'static [u8], mtime: u64) -> &'static Self {
        leak(Self { name, data, parent: None, thin_member: None, mtime })
    }

    /// A path that is not a regular file (a framework directory, say)
    /// reads as not found.
    fn open_impl(path: &Path, option_file: bool) -> io::Result<&'static Self> {
        if let Some(&mf) = FILE_CACHE.lock().unwrap().get(path.as_os_str()) {
            return Ok(mf);
        }
        let input = crate::repro::input_path(path);
        let mut file = File::open(&input)?;
        let metadata = file.metadata()?;
        let data = if metadata.is_file() {
            let id = file_id(&input, &metadata)?;
            let cell: &'static OnceLock<&'static [u8]> =
                CONTENTS.lock().unwrap().entry(id).or_insert_with(|| leak(OnceLock::new()));
            *cell.get_or_init(|| read_contents(&file, &metadata, path))
        } else if option_file {
            // Options such as -exported_symbols_list also accept /dev/null
            // and pipes. Their reported size is not the number of bytes.
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            leak_bytes(buf)
        } else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        let mf = Self::from_bytes(path.to_path_buf(), data, modification_time(&metadata));
        Ok(FILE_CACHE.lock().unwrap().entry(mf.name.as_os_str()).or_insert(mf))
    }

    /// Opens a file, returning `None` if it doesn't exist. Any other
    /// failure - permission denied, an unmappable file - is reported
    /// with the operating system's own words rather than as "not
    /// found".
    pub fn open(path: impl AsRef<Path>) -> Option<&'static Self> {
        let path = path.as_ref();
        match Self::open_impl(path, false) {
            Ok(mf) => Some(mf),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => fatal!("cannot open {}: {e}", path.display()),
        }
    }

    /// Opens a file, handing any failure to the caller to word.
    pub fn try_open(path: impl AsRef<Path>) -> io::Result<&'static Self> {
        Self::open_impl(path.as_ref(), false)
    }

    /// Opens a file that must exist.
    pub fn must_open(path: impl AsRef<Path>) -> &'static Self {
        let path = path.as_ref();
        Self::open_impl(path, false)
            .unwrap_or_else(|e| fatal!("cannot open {}: {e}", path.display()))
    }

    /// A member goes by "archive(member)" in traces and diagnostics.
    fn member_name(&self, name: &[u8]) -> PathBuf {
        let mut path = OsString::from(&self.name);
        path.push("(");
        path.push(os_str(name));
        path.push(")");
        path.into()
    }

    /// A regular archive already contains its members. A thin archive
    /// can name thousands of external files. Open them in parallel,
    /// keeping the archive's order for diagnostics and symbol resolution.
    pub fn members(&'static self) -> impl Iterator<Item = (&'static [u8], &'static Self)> {
        let entries = members(&self.name, self.data());
        let parent = Some(self);
        if !self.data.starts_with(b"!<thin>\n") {
            return rayon::iter::Either::Left(entries.map(move |entry| {
                let name = self.member_name(entry.name);
                let mf =
                    Self { name, data: entry.data, parent, thin_member: None, mtime: entry.date };
                (entry.name, leak(mf))
            }));
        }

        let names: Vec<_> = entries.map(|e| e.name).collect();
        let files: Vec<_> = names
            .into_par_iter()
            .map(|name| {
                let path = self.name.with_file_name(os_str(name));
                let file = Self::try_open(&path)
                    .map_err(|e| format!("cannot open {}: {}", path.display(), strerror(&e)));
                (name, file)
            })
            .collect();
        rayon::iter::Either::Right(files.into_iter().map(move |(entry, file)| {
            let file = file.unwrap_or_else(|msg| fatal!("{msg}"));
            let name = self.member_name(entry);
            (entry, leak(Self { name, parent, thin_member: Some(file), ..*file }))
        }))
    }

    /// A file the linker made in memory, under the name of the input it
    /// stands for (see mergeable::synthesize_object).
    pub fn synthesized(name: PathBuf, data: Vec<u8>) -> &'static Self {
        Self::from_bytes(name, leak_bytes(data), 0)
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }

    #[inline]
    pub fn data(&self) -> &'static [u8] {
        self.data
    }
}

/// The words for a file MappedFile::try_open failed on with `e`. Every
/// input is read whole, and an empty one refused, so a file that is
/// there but no regular one (which MappedFile takes for none) is one
/// that can't be mapped - a directory - or an empty one.
pub fn unreadable_file(path: &Path, e: &std::io::Error) -> String {
    let p = path.display();
    let found = std::fs::metadata(crate::repro::input_path(path))
        .ok()
        .filter(|_| e.kind() == std::io::ErrorKind::NotFound);
    match found {
        Some(md) if md.len() == 0 => "file is empty".to_string(),
        Some(_) => {
            let e = std::io::Error::from_raw_os_error(libc::EINVAL);
            let errno = strerror(&e);
            format!("cannot map {p}: {errno}")
        }
        None => {
            let errno = strerror(e);
            format!("cannot open {p}: {errno}")
        }
    }
}
