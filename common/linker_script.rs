//! Tokenization and version script syntax shared by ELF and MinGW.

use crate::bytes::display;
use crate::fatal;
use crate::mapped_file::MappedFile;
use crate::mem::leak_bytes;

fn get_line(input: &[u8], pos: usize) -> (usize, &[u8]) {
    let start = input[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let end = input[pos..].iter().position(|&b| b == b'\n').map_or(input.len(), |i| pos + i);
    (start, &input[start..end])
}

/// Position of a token's bytes within the script.
fn offset_of(input: &[u8], tok: &[u8]) -> usize {
    tok.as_ptr() as usize - input.as_ptr() as usize
}

pub fn unquote(s: &[u8]) -> &[u8] {
    match s.strip_prefix(b"\"") {
        Some(rest) => rest.strip_suffix(b"\"").unwrap_or(rest),
        None => s,
    }
}

pub fn has_wildcard(s: &[u8]) -> bool {
    s.iter().any(|&c| matches!(c, b'*' | b'?' | b'['))
}

/// Quoted names are literal. Escape them only for the glob matcher,
/// which handles wildcards and all C++ names. An exact symbol lookup
/// needs the original backslashes.
pub fn unquote_pattern(tok: &'static [u8], is_cpp: bool) -> &'static [u8] {
    if !tok.starts_with(b"\"") {
        return tok;
    }
    let s = unquote(tok);
    let needs_escape = has_wildcard(s) || (is_cpp && s.contains(&b'\\'));
    if !needs_escape {
        return s;
    }
    let mut out = Vec::with_capacity(s.len() * 2);
    for &c in s {
        if matches!(c, b'*' | b'?' | b'[' | b'\\') {
            out.push(b'\\');
        }
        out.push(c);
    }
    leak_bytes(out)
}

/// Reports a syntax error, pointing at the offending token.
pub fn syntax_error(mf: &MappedFile, tok: &[u8], msg: &str) -> ! {
    let input = mf.data();
    let pos = offset_of(input, tok).min(input.len().saturating_sub(1));
    let (line_start, line) = get_line(input, pos);
    let lineno = input[..line_start].iter().filter(|&&b| b == b'\n').count() + 1;
    let label = format!("{}:{}: ", mf.name.display(), lineno);
    let indent = "mold: fatal: ".len() + label.len();
    let column = pos - line_start;
    fatal!("{label}{}\n{}^ {msg}", display(line), " ".repeat(indent + column));
}

pub fn tokenize(mf: &'static MappedFile) -> Vec<&'static [u8]> {
    let mut tokens = Vec::new();
    let mut input = mf.data();

    while let Some(&c) = input.first() {
        // C's isspace also accepts vertical tabs.
        if c.is_ascii_whitespace() || c == b'\x0b' {
            input = &input[1..];
            continue;
        }

        if input.starts_with(b"/*") {
            let Some(pos) = memchr::memmem::find(&input[2..], b"*/") else {
                syntax_error(mf, input, "unclosed comment");
            };
            input = &input[pos + 4..];
            continue;
        }

        if c == b'#' {
            match input.iter().position(|&b| b == b'\n') {
                Some(pos) => input = &input[pos + 1..],
                None => break,
            }
            continue;
        }

        if c == b'"' {
            let Some(pos) = input[1..].iter().position(|&b| b == b'"') else {
                syntax_error(mf, input, "unclosed string literal");
            };
            tokens.push(&input[..pos + 2]);
            input = &input[pos + 2..];
            continue;
        }

        let is_word_char =
            |b: u8| b >= 0x80 || b.is_ascii_alphanumeric() || b"_.$/\\~=+[]*?-!^:".contains(&b);
        let len = match input.iter().position(|&b| !is_word_char(b)) {
            Some(0) => 1,
            Some(pos) => pos,
            None => input.len(),
        };
        tokens.push(&input[..len]);
        input = &input[len..];
    }
    tokens
}

pub fn skip<'t>(mf: &MappedFile, tok: &'t [&'static [u8]], expected: &str) -> &'t [&'static [u8]] {
    match tok.first() {
        None => fatal!("{}: expected '{expected}', but got EOF", mf.name.display()),
        Some(t) if *t == expected.as_bytes() => &tok[1..],
        Some(t) => syntax_error(mf, t, &format!("expected '{expected}'")),
    }
}

/// Matches a `global:` or `local:` label.
fn read_label<'t>(tok: &'t [&'static [u8]], label: &[u8]) -> Option<&'t [&'static [u8]]> {
    match tok {
        [first, rest @ ..] if first.strip_suffix(b":") == Some(label) => Some(rest),
        [first, b":", rest @ ..] if *first == label => Some(rest),
        _ => None,
    }
}

fn read_version_script_commands<'t>(
    mf: &MappedFile,
    mut tok: &'t [&'static [u8]],
    add: &mut impl FnMut(&'static [u8], bool, bool),
    mut is_global: bool,
    is_cpp: bool,
) -> &'t [&'static [u8]] {
    while let Some(&t) = tok.first() {
        if t == b"}" {
            break;
        }

        if let Some(rest) = read_label(tok, b"global") {
            is_global = true;
            tok = rest;
            continue;
        }
        if let Some(rest) = read_label(tok, b"local") {
            is_global = false;
            tok = rest;
            continue;
        }

        // Colons remain in tokens for C++ names and input paths. Strip
        // attached labels only while parsing version commands.
        let mut t = t;
        loop {
            if let Some(rest) = t.strip_prefix(b"global:") {
                is_global = true;
                t = rest;
            } else if let Some(rest) = t.strip_prefix(b"local:") {
                is_global = false;
                t = rest;
            } else {
                break;
            }
        }
        if t.is_empty() {
            tok = &tok[1..];
            continue;
        }

        if t == b"extern" {
            tok = &tok[1..];
            if tok.first() == Some(&&b"\"C\""[..]) {
                tok = skip(mf, &tok[1..], "{");
                tok = read_version_script_commands(mf, tok, add, is_global, false);
            } else {
                tok = skip(mf, tok, "\"C++\"");
                tok = skip(mf, tok, "{");
                tok = read_version_script_commands(mf, tok, add, is_global, true);
            }
            tok = skip(mf, tok, "}");
            tok = skip(mf, tok, ";");
            continue;
        }

        add(unquote_pattern(t, is_cpp), is_global, is_cpp);

        tok = &tok[1..];
        if tok.first() == Some(&&b"}"[..]) {
            break;
        }
        tok = skip(mf, tok, ";");
    }
    tok
}

/// Read one version definition after its optional name. The callback
/// receives each pattern, its visibility and whether to demangle C++ names.
/// ELF assigns version indices. MinGW only uses the visibility.
pub fn read_version_body<'t>(
    mf: &MappedFile,
    mut tok: &'t [&'static [u8]],
    mut add: impl FnMut(&'static [u8], bool, bool),
) -> &'t [&'static [u8]] {
    tok = skip(mf, tok, "{");
    tok = read_version_script_commands(mf, tok, &mut add, true, false);
    tok = skip(mf, tok, "}");
    if let Some(&t) = tok.first()
        && t != b";"
    {
        // A parent version, e.g. `} VER_1.0;`
        tok = &tok[1..];
    }
    skip(mf, tok, ";")
}
