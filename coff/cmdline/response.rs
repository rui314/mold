//! Windows command-line tokenization. This is shared by response files,
//! LINK and _LINK_, and each object's .drectve section. A backslash is
//! literal unless a run of backslashes ends at a double quote.

use std::borrow::Cow;
use std::ffi::OsString;

use mold_common::bytes::{is_space, os_str};
use mold_common::fatal;
use mold_common::mapped_file::MappedFile;

fn separator(c: u8) -> bool {
    is_space(c) || c == 0
}

/// Unquoted arguments can borrow the input, including paths containing
/// backslashes. Most directives and most object filenames need no copying.
pub(super) fn words(mut data: &[u8]) -> impl Iterator<Item = Cow<'_, [u8]>> {
    std::iter::from_fn(move || {
        let start = data.iter().position(|&c| !separator(c))?;
        data = &data[start..];
        let mut quoted = false;
        let mut buf = Vec::new();
        let mut begin = 0;
        let mut i = 0;
        while i < data.len() {
            let c = data[i];
            if c == b'"' {
                // 2n backslashes followed by a quote represent n backslashes
                // and a delimiter. The (2n+1)th escapes the quote instead.
                let mut j = i;
                while j > begin && data[j - 1] == b'\\' {
                    j -= 1;
                }
                let n = i - j;
                buf.extend_from_slice(&data[begin..j + n / 2]);
                if n % 2 != 0 {
                    buf.push(b'"');
                } else if quoted && data.get(i + 1) == Some(&b'"') {
                    buf.push(b'"');
                    i += 1;
                } else {
                    quoted = !quoted;
                }
                begin = i + 1;
            } else if !quoted && separator(c) {
                break;
            }
            i += 1;
        }
        let (token, rest) = data.split_at(i);
        data = rest;
        if begin == 0 {
            Some(Cow::Borrowed(token))
        } else {
            buf.extend_from_slice(&token[begin..]);
            Some(Cow::Owned(buf))
        }
    })
}

/// MSVC tools can write UTF-16 text files. rustc uses UTF-16LE with
/// a byte order mark when an MSVC command line no longer fits.
pub(super) fn decode(data: &[u8]) -> Result<Cow<'_, [u8]>, &'static str> {
    let little = data.starts_with(&[0xff, 0xfe]);
    if !little && !data.starts_with(&[0xfe, 0xff]) {
        return Ok(Cow::Borrowed(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)));
    }
    let (words, tail) = data[2..].as_chunks::<2>();
    if !tail.is_empty() {
        return Err("odd number of bytes in UTF-16 input");
    }
    let units = words
        .iter()
        .map(|&bytes| if little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) });
    let text = char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| "invalid UTF-16 input")?;
    Ok(Cow::Owned(text.into_bytes()))
}

fn expand_one(arg: &[u8], depth: usize, out: &mut Vec<OsString>) {
    let Some(path) = arg.strip_prefix(b"@") else {
        out.push(os_str(arg).to_owned());
        return;
    };
    let path = super::host_path(path);
    if depth >= 10 {
        fatal!("{}: response file nesting too deep", path.display());
    }
    let mf = MappedFile::must_open(&path);
    mf.set_dependency(false);
    let buf = decode(mf.data()).unwrap_or_else(|err| fatal!("{}: {err}", path.display()));
    let data = buf.strip_suffix(&[0]).unwrap_or(&buf);
    if data.contains(&0) {
        fatal!("{}: response file contains a NUL byte", path.display());
    }
    for token in words(data) {
        expand_one(&token, depth + 1, out);
    }
}

/// Expand command-line arguments in order. Do not open @files in directives.
pub(super) fn expand(argv: &[OsString], use_env: bool) -> (Vec<OsString>, bool) {
    let mut args = Vec::with_capacity(argv.len());
    for arg in argv {
        expand_one(arg.as_encoded_bytes(), 0, &mut args);
    }
    // Both /lib and /lldignoreenv may come from a response file.
    // The librarian still searches LIB but does not inherit linker
    // options such as /out from LINK or _LINK_.
    let mut librarian = false;
    for arg in args.iter().take_while(|s| *s != "--") {
        if let Some((name, None)) = super::option(arg) {
            if name.eq_ignore_ascii_case(b"lldignoreenv") {
                return (args, false);
            }
            librarian |= name.eq_ignore_ascii_case(b"lib");
        }
    }
    if !use_env || librarian {
        return (args, use_env);
    }
    if let Some(value) = std::env::var_os("LINK") {
        let mut before = Vec::new();
        for token in words(value.as_encoded_bytes()) {
            expand_one(&token, 0, &mut before);
        }
        args.splice(..0, before);
    }
    if let Some(value) = std::env::var_os("_LINK_") {
        for token in words(value.as_encoded_bytes()) {
            expand_one(&token, 0, &mut args);
        }
    }
    (args, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str) -> Vec<String> {
        words(s.as_bytes()).map(|s| String::from_utf8(s.into_owned()).unwrap()).collect()
    }

    #[test]
    fn windows_quotes() {
        assert_eq!(
            split(r#"/out:"my app.exe" "C:\src files\main.obj" "" test.lib"#),
            ["/out:my app.exe", r"C:\src files\main.obj", "", "test.lib"]
        );
        assert_eq!(
            split(r#"one"two "three "a""b" unclosed" xyz"#),
            ["onetwo three", "a\"b", "unclosed xyz"]
        );
        assert_eq!(split("\t/foo:bar\n\r\n\0 xyz\t"), ["/foo:bar", "xyz"]);
    }

    #[test]
    fn backslashes_before_quotes() {
        assert_eq!(
            split(r#""a\b" x\\y "foo\\" "x\\\"y" ab\"cd"#),
            [r"a\b", r"x\\y", "foo\\", "x\\\"y", "ab\"cd"]
        );
    }

    #[test]
    fn unicode_response_files() {
        let text = "/out:windows.exe 日本語.obj 𐀀.lib";
        let le: Vec<u8> =
            format!("\u{feff}{text}").encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> =
            format!("\u{feff}{text}").encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(&*decode(&le).unwrap(), text.as_bytes());
        assert_eq!(&*decode(&be).unwrap(), text.as_bytes());
        assert_eq!(&*decode(b"\xef\xbb\xbf/a").unwrap(), b"/a");
        assert!(decode(&le[..le.len() - 1]).is_err());
        assert!(decode(&[0xff, 0xfe, 0x00, 0xd8]).is_err());
    }
}
