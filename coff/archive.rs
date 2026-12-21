//! COFF static libraries and GNU thin archives. A thin member keeps its
//! original size in the header but has no body. The linker opens it by
//! name relative to the archive, so even short names go in the name table.

use std::io::Write;
use std::path::{Path, PathBuf};

use hashbrown::{HashMap, HashSet};
use mold_common::archive_file::read_archive_members;
use mold_common::mapped_file::MappedFile;
use mold_common::mem::leak_bytes;
use mold_common::output_file::{OutputFile, split_at_offsets};
use mold_common::path::{clean_path, path_bytes};
use rayon::prelude::*;

use crate::cmdline::Args;
use crate::coff::*;
use crate::{lto, reader};

pub fn write(args: &Args, thin: bool) -> Result<(), String> {
    let files: Vec<_> = args.inputs.par_iter().map(|p| reader::open(args, p, false)).collect();

    // lib.exe ignores repeated command-line paths but keeps all the
    // members of an input library, even if their names coincide.
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    for file in files {
        if !seen.insert(file.name.as_os_str()) {
            continue;
        }
        match get_file_type(file.data()) {
            FileType::Archive if thin => {
                return Err(format!(
                    "{}: cannot reference embedded objects in a thin archive",
                    file.name.display()
                ));
            }
            FileType::Archive | FileType::ThinArchive => {
                members.extend(read_archive_members(Path::new(""), file));
            }
            _ => members.push(file),
        }
    }

    let output = if args.output.as_os_str().is_empty() {
        let first = members.first().ok_or("cannot infer output name for an empty archive")?;
        first.name.with_extension("lib")
    } else {
        args.output.clone()
    };

    // MSVC stores members in reverse command-line order. When several
    // objects define the same symbol, the first one stored wins.
    members.reverse();
    let symbols: Vec<_> = members
        .par_iter()
        .map(|file| symbols(file).map_err(|err| format!("{}: {err}", file.name.display())))
        .collect::<Result<_, _>>()?;

    let mut names = Vec::new();
    if thin {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let dir = clean_path(&cwd.join(&output));
        let dir = dir.parent().ok_or("invalid output path")?;
        for file in &members {
            names.push(relative_path(&cwd, dir, &file.name));
        }
    }

    let mut index = Index::new(thin, members.len());
    let mut defined = HashSet::new();
    let mut headers = Vec::with_capacity(members.len());
    for (i, file) in members.iter().enumerate() {
        let name = if thin { &names[i] } else { path_bytes(&file.name) };
        if file.size() as u64 > 9_999_999_999 {
            return Err(format!("{}: archive member is too large", file.name.display()));
        }
        headers.push(index.add(name, file.size()));
        for &sym in &symbols[i] {
            if !index.coff || defined.insert(sym) {
                index.symbol(b"", sym);
            }
        }
    }

    let head = index.finish()?;
    let mut out = OutputFile::open(&output, head.len() as u64 + index.size, 0o666, false, true);
    let (buf, body) = out.buf().split_at_mut(head.len());
    buf.copy_from_slice(&head);
    split_at_offsets(body, &index.offsets).into_par_iter().zip(headers).zip(members).for_each(
        |((buf, header), file)| {
            let (buf, data) = buf.split_at_mut(60);
            buf.copy_from_slice(&header);
            if !thin {
                data[..file.size()].copy_from_slice(file.data());
                if data.len() != file.size() {
                    data[file.size()] = b'\n';
                }
            }
        },
    );
    out.close();
    Ok(())
}

// Keep absolute paths absolute. Rebase relative paths without requiring
// the output file to exist yet or resolving symbolic links.
fn relative_path(cwd: &Path, dir: &Path, path: &Path) -> Vec<u8> {
    let mut target = clean_path(&cwd.join(path));
    if path.is_relative() {
        let common = dir.components().zip(target.components()).take_while(|(a, b)| a == b).count();
        if common > 0 {
            let mut rel = PathBuf::new();
            for _ in dir.components().skip(common) {
                rel.push("..");
            }
            rel.extend(target.components().skip(common));
            target = rel;
        }
    }
    let mut name = target.into_os_string().into_encoded_bytes();
    if cfg!(windows) {
        for c in &mut name {
            if *c == b'\\' {
                *c = b'/';
            }
        }
    }
    name
}

fn symbols(file: &'static MappedFile) -> Result<Vec<&'static [u8]>, String> {
    let data = file.data();
    let mut names = Vec::new();
    let machine = match get_file_type(data) {
        FileType::Object => {
            let obj = CoffObject::parse(data)?;
            for (_, sym) in obj.symbols.iter() {
                // A common symbol has no section but its value is the
                // allocation size. Weak aliases also define a name.
                if sym.storage_class() == IMAGE_SYM_CLASS_EXTERNAL {
                    let sec = sym.section_number();
                    if sec > 0 || sec == IMAGE_SYM_ABSOLUTE || (sec == 0 && sym.value() != 0) {
                        names.push(sym.name()?);
                    }
                } else if sym
                    .weak_external()
                    .is_some_and(|w| w.characteristics == IMAGE_WEAK_EXTERN_SEARCH_ALIAS)
                {
                    names.push(sym.name()?);
                }
            }
            obj.machine
        }
        FileType::Import => {
            let imp = ImportObject::parse(data)?;
            names.push(leak_bytes([b"__imp_".as_slice(), imp.name].concat()));
            if imp.ty != IMPORT_DATA {
                names.push(imp.name);
            }
            imp.machine
        }
        FileType::Bitcode => {
            let module = lto::parse(&file.name.to_string_lossy(), data)?;
            for sym in module.symbols {
                if matches!(sym.kind, lto::Kind::Defined | lto::Kind::Weak | lto::Kind::Common(_)) {
                    names.push(sym.name);
                }
            }
            return Ok(names);
        }
        FileType::Resource => return Ok(names),
        _ => return Err("expected a COFF object, LLVM bitcode or a resource file".into()),
    };
    // CRT libraries include machine-independent alias objects.
    if machine != IMAGE_FILE_MACHINE_AMD64 && machine != IMAGE_FILE_MACHINE_UNKNOWN {
        return Err(format!("incompatible machine type {machine:#x}, expected x64"));
    }
    Ok(names)
}

// Static libraries and import libraries use the same index. All member
// offsets are relative to the end of the index until we know its size.
#[derive(Default)]
pub struct Index<'a> {
    thin: bool,
    coff: bool,
    size: u64,
    offsets: Vec<u64>,
    names: HashMap<&'a [u8], usize>,
    longnames: Vec<u8>,
    // sym_members[i] identifies the member defining the i-th name in strings.
    sym_members: Vec<usize>,
    strings: Vec<u8>,
}

impl<'a> Index<'a> {
    pub fn new(thin: bool, count: usize) -> Self {
        // The second COFF linker member has 16-bit member indices. Use
        // GNU format when these would overflow, as for a thin archive.
        Self { thin, coff: !thin && count < u16::MAX as usize, ..Default::default() }
    }

    pub fn add(&mut self, name: &'a [u8], size: usize) -> [u8; 60] {
        self.offsets.push(self.size);
        self.size += 60;
        if !self.thin {
            self.size += (size as u64).next_multiple_of(2);
        }

        if self.thin || name.len() >= 16 || name.contains(&b'/') {
            let offset = self.names.entry(name).or_insert_with(|| {
                let offset = self.longnames.len();
                self.longnames.extend_from_slice(name);
                self.longnames.extend_from_slice(if self.coff { b"\0" } else { b"/\n" });
                offset
            });
            member_header(format!("/{offset}").as_bytes(), size)
        } else {
            let mut header = member_header(name, size);
            header[name.len()] = b'/';
            header
        }
    }

    pub fn symbol(&mut self, prefix: &[u8], name: &[u8]) {
        self.sym_members.push(self.offsets.len() - 1);
        self.strings.extend_from_slice(prefix);
        self.strings.extend_from_slice(name);
        self.strings.push(0);
    }

    // The first linker member lists archive offsets and symbol names in
    // member order, in big endian. The second uses little-endian indices
    // into an offset array, in lexicographic order for binary search.
    pub fn finish(&self) -> Result<Vec<u8>, String> {
        let n = self.sym_members.len();
        let m = self.offsets.len();
        let strings = self.strings.len();
        let first = (4 + n * 4 + strings).next_multiple_of(2);
        let second = (8 + m * 4 + n * 2 + strings).next_multiple_of(2);
        let mut size = 8 + 60 + first;
        if self.coff {
            size += 60 + second;
        }
        if !self.longnames.is_empty() {
            size += 60 + self.longnames.len().next_multiple_of(2);
        }
        if size as u64 + self.size > u32::MAX as u64 {
            return Err("archive is too large".into());
        }

        let offset = |i: usize| (size as u64 + self.offsets[i]) as u32;
        let mut buf = Vec::with_capacity(size);
        buf.extend_from_slice(if self.thin { b"!<thin>\n" } else { b"!<arch>\n" });
        buf.extend_from_slice(&member_header(b"/", first));
        buf.extend_from_slice(&(n as u32).to_be_bytes());
        for &i in &self.sym_members {
            buf.extend_from_slice(&offset(i).to_be_bytes());
        }
        buf.extend_from_slice(&self.strings);
        if !buf.len().is_multiple_of(2) {
            buf.push(0);
        }

        if self.coff {
            let mut symbols: Vec<_> =
                self.strings.split(|&c| c == 0).zip(self.sym_members.iter().copied()).collect();
            symbols.par_sort_unstable();
            buf.extend_from_slice(&member_header(b"/", second));
            buf.extend_from_slice(&(m as u32).to_le_bytes());
            for i in 0..m {
                buf.extend_from_slice(&offset(i).to_le_bytes());
            }
            buf.extend_from_slice(&(n as u32).to_le_bytes());
            for &(_, i) in &symbols {
                buf.extend_from_slice(&((i + 1) as u16).to_le_bytes());
            }
            for (name, _) in symbols {
                buf.extend_from_slice(name);
                buf.push(0);
            }
            if !buf.len().is_multiple_of(2) {
                buf.push(0);
            }
        }
        if !self.longnames.is_empty() {
            let len = self.longnames.len().next_multiple_of(2);
            buf.extend_from_slice(&member_header(b"//", len));
            buf.extend_from_slice(&self.longnames);
            if !buf.len().is_multiple_of(2) {
                buf.push(b'\n');
            }
        }
        debug_assert_eq!(buf.len(), size);
        Ok(buf)
    }
}

fn member_header(name: &[u8], size: usize) -> [u8; 60] {
    let mut header = [b' '; 60];
    header[..name.len()].copy_from_slice(name);
    // The name table omits all metadata. The other members have a
    // deterministic timestamp, owner and mode, as in llvm-lib.
    if name != b"//" {
        for i in [16, 28, 34] {
            header[i] = b'0';
        }
        header[40..43].copy_from_slice(if name == b"/" { b"0  " } else { b"644" });
    }
    write!(&mut header[48..58], "{size}").unwrap();
    header[58..].copy_from_slice(b"`\n");
    header
}
