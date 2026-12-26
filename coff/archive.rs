//! COFF static libraries and GNU thin archives. A thin member keeps its
//! original size in the header but has no body. The linker opens it by
//! name relative to the archive, so even short names go in the name table.

use std::path::{Path, PathBuf};

use hashbrown::HashSet;
use mold_common::archive_file::member_header;
use mold_common::output_file::{OutputFile, split_at_offsets};
use mold_common::path::clean_path;
use rayon::prelude::*;

use crate::cmdline::Args;
use crate::coff::*;
use crate::{reader, repro};

pub fn write(args: &Args, thin: bool) -> Result<(), String> {
    let files: Vec<_> = args.inputs.par_iter().map(|p| reader::open(args, p, false)).collect();

    // lib.exe ignores repeated command-line paths but keeps all the
    // members of an input library, even if their names coincide.
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    for &file in &files {
        if !seen.insert(file.name) {
            continue;
        }
        match get_file_type(file.data) {
            FileType::Archive if thin => {
                return Err(format!("{file}: cannot reference embedded objects in a thin archive"));
            }
            FileType::Archive | FileType::ThinArchive => {
                members.par_extend(file.members());
            }
            _ => members.push(file),
        }
    }

    let output = if args.output.as_os_str().is_empty() {
        let first = members.first().ok_or("cannot infer output name for an empty archive")?;
        first.path().with_extension("lib")
    } else {
        args.output.clone()
    };
    repro::start(args, &output, files.iter().copied());

    // MSVC stores members in reverse command-line order. When several
    // objects define the same symbol, the first one stored wins.
    members.reverse();

    // mold reads the members directly and never consults an archive
    // symbol index. This also lets us archive bitcode without LLVM.
    let mut longnames = Vec::new();
    let mut headers = Vec::with_capacity(members.len());
    let mut offsets = Vec::with_capacity(members.len());
    let mut size = 0;
    let base = if thin {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let path = clean_path(&cwd.join(&output));
        let dir = path.parent().ok_or("invalid output path")?;
        Some((cwd, dir.to_owned()))
    } else {
        None
    };
    for file in &members {
        let len = file.data.len();
        if len as u64 > 9_999_999_999 {
            return Err(format!("{file}: archive member is too large"));
        }
        let header = if thin || file.name.len() >= 16 || file.name.contains(&b'/') {
            let offset = longnames.len();
            if let Some((cwd, dir)) = &base {
                longnames.extend_from_slice(&relative_path(cwd, dir, file.path()));
            } else {
                longnames.extend_from_slice(file.name);
            }
            longnames.extend_from_slice(b"/\n");
            member_header(format!("/{offset}").as_bytes(), len)
        } else {
            let mut header = member_header(file.name, len);
            header[file.name.len()] = b'/';
            header
        };
        headers.push(header);
        offsets.push(size);
        size += 60;
        if !thin {
            size += (len as u64).next_multiple_of(2);
        }
    }

    let mut head = if thin { b"!<thin>\n" } else { b"!<arch>\n" }.to_vec();
    if !longnames.is_empty() {
        if !longnames.len().is_multiple_of(2) {
            longnames.push(b'\n');
        }
        head.extend_from_slice(&member_header(b"//", longnames.len()));
        head.extend_from_slice(&longnames);
    }
    let mut out = OutputFile::open(&output, head.len() as u64 + size, 0o666, false, true);
    let (buf, body) = out.buf().split_at_mut(head.len());
    buf.copy_from_slice(&head);
    split_at_offsets(body, &offsets).into_par_iter().zip(headers).zip(members).for_each(
        |((buf, header), file)| {
            let (buf, data) = buf.split_at_mut(60);
            buf.copy_from_slice(&header);
            if !thin {
                data[..file.data.len()].copy_from_slice(file.data);
                if data.len() != file.data.len() {
                    data[file.data.len()] = b'\n';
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
