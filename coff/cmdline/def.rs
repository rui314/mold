//! MSVC module-definition files. Unlike a response file, a .def file
//! uses ';' for comments and '=' and ',' as tokens in their own right.

use std::path::{Path, PathBuf};

use super::{Args, Export, Result, number, response, version};
use crate::input_files::must_read;

pub(super) fn read(path: &Path, args: &mut Args) -> Result<()> {
    let data = must_read(path);
    super::repro::record(path, data);
    let bytes = response::decode(data).map_err(|e| format!("{}: {e}", path.display()))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{}: invalid UTF-8", path.display()))?;
    parse(text, args).map_err(|e| format!("{}:{e}", path.display()))
}

fn tokens(mut line: &str) -> Result<Vec<&str>> {
    let mut words = Vec::new();
    loop {
        line = line.trim_start();
        match line.as_bytes().first() {
            None | Some(b';') => return Ok(words),
            Some(b'"') => {
                let (word, rest) = line[1..].split_once('"').ok_or("unterminated quoted name")?;
                words.push(word);
                line = rest;
            }
            Some(b'=' | b',') => {
                words.push(&line[..1]);
                line = &line[1..];
            }
            _ => {
                let end = line.find([' ', '\t', ';', ',', '=', '"']).unwrap_or(line.len());
                words.push(&line[..end]);
                line = &line[end..];
            }
        }
    }
}

fn parse(text: &str, args: &mut Args) -> Result<()> {
    let mut in_exports = false;
    for (i, line) in text.trim_end_matches('\0').lines().enumerate() {
        let words = tokens(line).map_err(|e| format!("{}: {e}", i + 1))?;
        if words.is_empty() {
            continue;
        }
        let quoted = line.trim_start().starts_with('"');
        parse_line(&words, quoted, args, &mut in_exports).map_err(|e| format!("{}: {e}", i + 1))?;
    }
    Ok(())
}

fn parse_line(words: &[&str], quoted: bool, args: &mut Args, in_exports: &mut bool) -> Result<()> {
    let key = if quoted { "" } else { words[0] };
    let rest = &words[1..];
    match key {
        "EXPORTS" => {
            *in_exports = true;
            exports(rest, args)?;
            return Ok(());
        }
        "LIBRARY" | "NAME" => {
            let mut tail = rest;
            if let [name, r @ ..] = rest
                && *name != "BASE"
            {
                let mut path = PathBuf::from(*name);
                if path.extension().is_none() {
                    path.set_extension(if key == "LIBRARY" { "dll" } else { "exe" });
                }
                args.module_name = Some(path.to_string_lossy().into_owned());
                if args.output.as_os_str().is_empty() {
                    args.output = path;
                }
                tail = r;
            }
            match tail {
                [] => (),
                ["BASE", "=", addr] => args.image_base = Some(number(addr)?),
                _ => return Err(format!("invalid {key} directive")),
            }
        }
        "VERSION" => {
            let [s] = rest else {
                return Err("expected VERSION major[.minor]".into());
            };
            args.version = version(s)?;
        }
        "STACKSIZE" | "HEAPSIZE" => {
            let size = if key == "STACKSIZE" { &mut args.stack } else { &mut args.heap };
            match rest {
                [reserve] => size.0 = number(reserve)?,
                [reserve, ",", commit] => *size = (number(reserve)?, number(commit)?),
                _ => return Err(format!("expected {key} reserve[,commit]")),
            }
        }
        _ if *in_exports => return exports(words, args),
        _ => return Err(format!("unknown directive: {}", words[0])),
    }
    *in_exports = false;
    Ok(())
}

fn exports(mut words: &[&str], args: &mut Args) -> Result<()> {
    while let [name, rest @ ..] = words {
        if *name == "=" || *name == "," {
            return Err("expected an export name".into());
        }
        let alias = match rest {
            ["=", "=", ..] => return Err("unsupported export alias '=='".into()),
            ["=", target, r @ ..] => {
                words = r;
                Some(*target)
            }
            ["="] => return Err(format!("missing alias for {name}")),
            _ => {
                words = rest;
                None
            }
        };
        let mut export = Export::new(name, alias)?;
        while let [attr, r @ ..] = words {
            match *attr {
                "@" => {
                    let Some((&n, tail)) = r.split_first() else {
                        return Err(format!("missing ordinal for {name}"));
                    };
                    export.attribute(&format!("@{n}"))?;
                    words = tail;
                    continue;
                }
                "DATA" | "PRIVATE" | "CONSTANT" | "NONAME" => export.attribute(attr)?,
                s if s.starts_with('@') && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit) => {
                    export.attribute(s)?
                }
                "EXPORTAS" => {
                    let Some((&name, tail)) = r.split_first() else {
                        return Err("missing EXPORTAS name".into());
                    };
                    export.export_as(name)?;
                    words = tail;
                    break;
                }
                _ => break,
            }
            words = r;
        }
        export.check()?;
        args.directives.exports.push(export);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_definition() {
        let text = r#"
            LIBRARY "library name" BASE = 0x180000000
            STACKSIZE 65536, 4096
            HEAPSIZE 200000
            VERSION 2.13
            EXPORTS c_function @3 NONAME
                "has;semicolon" = ?foo@@YAXXZ @ 4 PRIVATE ; embedded ';'
                Alias=KERNEL32.Sleep Another=KERNEL32.#124
                variable DATA
                "NAME" CONSTANT
        "#;
        let mut a = Args::new();
        parse(text, &mut a).unwrap();
        assert_eq!(a.module_name.as_deref(), Some("library name.dll"));
        assert_eq!(a.output, Path::new("library name.dll"));
        assert_eq!(a.stack, (65536, 4096));
        assert_eq!(a.heap, (200000, 4096));
        assert_eq!(a.image_base, Some(0x180000000));
        assert_eq!(a.version, (2, 13));
        let e = &a.directives.exports;
        assert_eq!(e.len(), 6);
        assert_eq!(e[0].ordinal, Some(3));
        assert!(e[0].noname);
        assert_eq!(e[1].name, "has;semicolon");
        assert_eq!(e[1].target, "?foo@@YAXXZ");
        assert_eq!(e[1].ordinal, Some(4));
        assert!(e[1].private);
        assert_eq!(e[2].forward_to.as_deref(), Some("KERNEL32.Sleep"));
        assert_eq!(e[3].forward_to.as_deref(), Some("KERNEL32.#124"));
        assert!(e[4].data);
        assert_eq!(e[5].name, "NAME");
        assert!(e[5].constant);
    }

    #[test]
    fn malformed_definition() {
        for s in ["EXPORTS a =", "EXPORTS foo NONAME", "LIBRARY \"bad", "STACKSIZE 1,"] {
            assert!(parse(s, &mut Args::new()).is_err(), "{s}");
        }
    }
}
