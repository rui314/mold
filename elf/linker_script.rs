//! On Linux, /usr/lib/x86_64-linux-gnu/libc.so is not actually
//! a shared object file but an ASCII text file containing a linker
//! script to include a "real" libc.so file. Therefore, we need to
//! support a (very limited) subset of the linker script language.
//!
//! The supported subset also includes `OUTPUT_FORMAT`, `PROVIDE`,
//! `PROVIDE_HIDDEN`, symbol assignments, version scripts and dynamic lists.

use std::path::{Path, PathBuf};

use mold_common::bytes::{display, os_str};
use mold_common::mapped_file::{MappedFile, apply_chroot, must_open_file};
use mold_common::mem::leak_bytes;
use mold_common::path::clean_path;
use mold_common::{error, fatal, warn};

use crate::arch::Target;
use crate::chunks::ChunkId;
use crate::cmdline::{DefsymValue, ReaderContext};
use crate::context::Context;
use crate::elf::*;
use crate::reader;
use crate::symbol::SymbolId;

/// A version script pattern.
#[derive(Clone, Debug)]
pub struct VersionPattern {
    pub pattern: &'static [u8],
    pub source: &'static Path,
    pub ver_str: &'static [u8],
    pub ver_idx: u16,
    pub is_cpp: bool,
}

/// A dynamic list pattern.
#[derive(Clone, Debug)]
pub struct DynamicPattern {
    pub pattern: &'static [u8],
    pub source: &'static Path,
    pub is_cpp: bool,
}

/// A simple linker script value expression.
#[derive(Clone, Debug)]
pub enum Expr {
    Num(u64),
    Addr(&'static [u8]),
    Sizeof(&'static [u8]),
    Add(Box<Self>, Box<Self>),
    Sub(Box<Self>, Box<Self>),
}

impl Expr {
    /// Returns the section the expression is relative to (None for an
    /// absolute expression) and its value.
    pub fn evaluate<E: Target>(&self, ctx: &Context<E>) -> Result<(Option<ChunkId>, u64), ()> {
        let find = |name: &[u8]| {
            ctx.chunks.iter().copied().find(|&c| !c.is_header() && ctx.chunk_header(c).name == name)
        };

        match self {
            Expr::Num(val) => Ok((None, *val)),
            Expr::Sizeof(name) => {
                let size = find(name).map_or(0, |c| ctx.chunk_header(c).shdr.sh_size.get());
                Ok((None, size))
            }
            Expr::Addr(name) => {
                let Some(c) = find(name) else {
                    error!(
                        "linker script: ADDR() referenced non-existent section: {}",
                        display(name)
                    );
                    return Err(());
                };
                Ok((Some(c), ctx.chunk_header(c).shdr.sh_addr.get()))
            }
            Expr::Add(lhs, rhs) => {
                let (a, x) = lhs.evaluate(ctx)?;
                let (b, y) = rhs.evaluate(ctx)?;
                if let (Some(a), Some(b)) = (a, b) {
                    error!(
                        "linker script: invalid addition of two section-relative values: {} and {}",
                        ctx.chunk_header(a).name,
                        ctx.chunk_header(b).name
                    );
                    return Err(());
                }
                Ok((a.or(b), x.wrapping_add(y)))
            }
            Expr::Sub(lhs, rhs) => {
                let (a, x) = lhs.evaluate(ctx)?;
                let (b, y) = rhs.evaluate(ctx)?;
                if let (None, Some(c)) = (a, b) {
                    error!(
                        "linker script: invalid subtraction of section-relative value: {}",
                        ctx.chunk_header(c).name
                    );
                    return Err(());
                }
                let section = if b.is_some() { None } else { a };
                Ok((section, x.wrapping_sub(y)))
            }
        }
    }
}

/// A `PROVIDE` or `PROVIDE_HIDDEN` symbol assignment from a linker script.
#[derive(Clone, Debug)]
pub struct Provide {
    pub sym: SymbolId,
    pub expr: Expr,
    pub hidden: bool,
}

pub struct Script<'a, E: Target> {
    ctx: &'a mut Context<E>,
    rctx: &'a mut ReaderContext,
    mf: &'static MappedFile,
}

fn get_line(input: &[u8], pos: usize) -> (usize, &[u8]) {
    let start = input[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let end = input[pos..].iter().position(|&b| b == b'\n').map_or(input.len(), |i| pos + i);
    (start, &input[start..end])
}

/// Position of a token's bytes within the script.
fn offset_of(input: &[u8], tok: &[u8]) -> usize {
    tok.as_ptr() as usize - input.as_ptr() as usize
}

fn unquote(s: &[u8]) -> &[u8] {
    match s.strip_prefix(b"\"") {
        Some(rest) => rest.strip_suffix(b"\"").unwrap_or(rest),
        None => s,
    }
}

/// Version scripts and dynamic lists take a quoted name literally, while
/// an unquoted one is a glob pattern. We escape glob metacharacters in a
/// quoted name so that the pattern matcher treats them as literals.
fn unquote_pattern(tok: &'static [u8]) -> &'static [u8] {
    if !tok.starts_with(b"\"") {
        return tok;
    }
    let s = unquote(tok);
    if !s.iter().any(|&c| matches!(c, b'*' | b'?' | b'[' | b'\\')) {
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
fn syntax_error(mf: &MappedFile, tok: &[u8], msg: &str) -> ! {
    let input = mf.data();
    let pos = offset_of(input, tok).min(input.len().saturating_sub(1));
    let (line_start, line) = get_line(input, pos);
    let lineno = input[..line_start].iter().filter(|&&b| b == b'\n').count() + 1;
    let label = format!("{}:{}: ", mf.name.display(), lineno);
    let indent = "mold: fatal: ".len() + label.len();
    let column = pos - line_start;
    fatal!("{label}{}\n{}^ {msg}", display(line), " ".repeat(indent + column));
}

fn tokenize(mf: &'static MappedFile) -> Vec<&'static [u8]> {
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

fn is_in_sysroot<E: Target>(ctx: &Context<E>, path: &Path) -> bool {
    // An empty sysroot stands for the root directory, which contains every file.
    if ctx.args.sysroot.as_os_str().is_empty() {
        return true;
    }
    let sysroot = apply_chroot(&ctx.args.chroot, &ctx.args.sysroot);
    let (Ok(path), Ok(sysroot)) = (path.canonicalize(), sysroot.canonicalize()) else {
        return false;
    };
    path != sysroot && path.starts_with(&sysroot)
}

/// Opens a file named by a script, retaining the pathname's original bytes.
fn resolve_path<E: Target>(
    ctx: &Context<E>,
    rctx: &ReaderContext,
    mf: &'static MappedFile,
    tok: &'static [u8],
    check_target: bool,
) -> &'static MappedFile {
    let s = unquote(tok);
    let name = Path::new(os_str(s));
    let chroot = &ctx.args.chroot;
    // Opens `path`, to which --chroot has already been applied.
    let open = |path: &Path| -> Option<&'static MappedFile> {
        let mf = MappedFile::open(path)?;
        if check_target
            && let Some(target) = reader::get_machine_type(ctx, rctx, mf)
            && target != E::NAME
        {
            warn!(
                "{}: skipping incompatible file: {target} (e_machine {})",
                path.display(),
                E::E_MACHINE
            );
            return None;
        }
        Some(mf)
    };
    let in_sysroot = |suffix: &[u8]| {
        let mut path = ctx.args.sysroot.as_os_str().to_os_string();
        path.push(os_str(suffix));
        PathBuf::from(path)
    };

    // Absolute names in a script within the sysroot are relative to that root.
    if name.is_absolute() && is_in_sysroot(ctx, &mf.name) {
        return must_open_file(chroot, in_sysroot(s));
    }
    if let Some(rest) = s.strip_prefix(b"=") {
        return must_open_file(chroot, in_sysroot(rest));
    }
    if let Some(lib) = s.strip_prefix(b"-l") {
        return reader::find_library(ctx, rctx, os_str(lib));
    }
    if !name.is_absolute() {
        let path = clean_path(&mf.name.parent().unwrap_or(Path::new(".")).join(name));
        if let Some(mf) = open(&path) {
            return mf;
        }
    }
    if let Some(mf) = open(&apply_chroot(chroot, name)) {
        return mf;
    }
    for dir in &ctx.args.library_paths {
        let path = dir.join(name.strip_prefix("/").unwrap_or(name));
        if let Some(mf) = open(&apply_chroot(chroot, &path)) {
            return mf;
        }
    }
    syntax_error(mf, tok, &format!("library not found: {}", display(s)));
}

/// The directories that the `SEARCH_DIR` commands of a script add to
/// the library search path.
pub fn search_dirs(mf: &'static MappedFile) -> Vec<PathBuf> {
    let tokens = tokenize(mf);
    tokens
        .windows(4)
        .filter_map(|w| match w {
            [b"SEARCH_DIR", b"(", dir, b")"] => Some(PathBuf::from(os_str(unquote(dir)))),
            _ => None,
        })
        .collect()
}

/// The target a script produces output for: the one `OUTPUT_FORMAT`
/// names, or else that of the first file it names.
pub fn output_target<E: Target>(
    ctx: &Context<E>,
    rctx: &ReaderContext,
    mf: &'static MappedFile,
) -> Option<&'static str> {
    let tokens = tokenize(mf);
    let tok: &[&'static [u8]] = &tokens;

    if let [b"OUTPUT_FORMAT", b"(", format, ..] = tok {
        match *format {
            b"elf64-x86-64" => return Some("x86_64"),
            b"elf32-i386" => return Some("i386"),
            _ => {}
        }
    }

    if let [b"INPUT" | b"GROUP", b"(", rest @ ..] = tok {
        let path = match rest {
            [b"AS_NEEDED", b"(", path, ..] | [path, ..] => *path,
            [] => return None,
        };
        let named = resolve_path(ctx, rctx, mf, path, false);
        return reader::get_machine_type(ctx, rctx, named);
    }
    None
}

impl<'a, E: Target> Script<'a, E> {
    pub fn new(
        ctx: &'a mut Context<E>,
        rctx: &'a mut ReaderContext,
        mf: &'static MappedFile,
    ) -> Self {
        Script { ctx, rctx, mf }
    }

    fn error(&self, tok: &[u8], msg: &str) -> ! {
        syntax_error(self.mf, tok, msg)
    }

    fn skip<'t>(&self, tok: &'t [&'static [u8]], expected: &str) -> &'t [&'static [u8]] {
        match tok.first() {
            None => fatal!("{}: expected '{expected}', but got EOF", self.mf.name.display()),
            Some(t) if *t == expected.as_bytes() => &tok[1..],
            Some(t) => self.error(t, &format!("expected '{expected}'")),
        }
    }

    fn read_output_format<'t>(&self, tok: &'t [&'static [u8]]) -> &'t [&'static [u8]] {
        let tok = self.skip(tok, "(");
        match tok.iter().position(|t| *t == b")") {
            Some(pos) => &tok[pos + 1..],
            None => fatal!("{}: expected ')', but got EOF", self.mf.name.display()),
        }
    }

    /// Reads a SECTIONS command. mold always uses its own section layout,
    /// which follows GNU ld's default linker script, so we accept only
    /// scripts that are a default script with a different base address,
    /// which is what scripts that come with toolchains and products
    /// usually are. We take the base address and ignore the rest. Commands
    /// that place sections at specific addresses or in memory regions are
    /// rejected.
    fn read_sections<'t>(&mut self, tok: &'t [&'static [u8]]) -> &'t [&'static [u8]] {
        let mut tok = self.skip(tok, "{");
        let mut depth = 1;
        let mut seen_base = false;

        while depth > 0 {
            let Some(&t) = tok.first() else {
                fatal!("{}: expected '}}', but got EOF", self.mf.name.display());
            };
            match t {
                b"{" => depth += 1,
                b"}" => depth -= 1,
                b">" | b"AT" | b"AT>" => self.error(t, "unsupported: placement of a section"),
                _ if depth == 1 && tok.get(1) == Some(&b":".as_slice()) && is_number(t) => {
                    if parse_number(t) != Some(0) {
                        self.error(t, "unsupported: address of an output section");
                    }
                }
                // `. = <expr>;` sets the location counter. The first one
                // that skips the headers sets the base address.
                b"." if depth == 1 && tok.get(1) == Some(&b"=".as_slice()) => {
                    let end = tok.iter().position(|t| *t == b";").unwrap_or(tok.len());
                    let expr = &tok[2..end];
                    let num =
                        expr.iter().flat_map(|t| t.split(|&b| b == b'+')).find_map(parse_number);
                    if !seen_base && expr.iter().any(|t| t.ends_with(b"SIZEOF_HEADERS")) {
                        seen_base = true;
                        if let Some(base) = num
                            && !self.ctx.args.image_base_is_set
                        {
                            if base % self.ctx.args.page_size != 0 {
                                self.error(
                                    t,
                                    "the base address is not a multiple of the page size",
                                );
                            }
                            self.ctx.args.image_base = base;
                        }
                    } else if let [t] = expr
                        && is_number(t)
                    {
                        self.error(t, "unsupported: assignment of an address to `.'");
                    }
                    tok = &tok[end..];
                    continue;
                }
                _ => {}
            }
            tok = &tok[1..];
        }
        tok
    }

    fn read_group<'t>(&mut self, mut tok: &'t [&'static [u8]]) -> &'t [&'static [u8]] {
        tok = self.skip(tok, "(");

        while let Some(&t) = tok.first() {
            if t == b")" {
                break;
            }
            if t == b"AS_NEEDED" {
                let orig = self.rctx.as_needed;
                self.rctx.as_needed = true;
                tok = self.read_group(&tok[1..]);
                self.rctx.as_needed = orig;
                continue;
            }

            let mf = resolve_path(self.ctx, self.rctx, self.mf, t, true);
            let mut child = self.rctx.next_child();
            reader::read_file(self.ctx, &mut child, mf);
            tok = &tok[1..];
        }

        if tok.is_empty() {
            fatal!("{}: expected ')', but got EOF", self.mf.name.display());
        }
        &tok[1..]
    }

    pub fn parse_linker_script(&mut self) {
        let tokens = tokenize(self.mf);
        let mut tok: &[&'static [u8]] = &tokens;

        while let Some(&t) = tok.first() {
            if t == b"OUTPUT_FORMAT" {
                tok = self.read_output_format(&tok[1..]);
            } else if t == b"INPUT" || t == b"GROUP" {
                tok = self.read_group(&tok[1..]);
            } else if t == b"OUTPUT_ARCH" || t == b"SEARCH_DIR" {
                // The SEARCH_DIRs of -T scripts were taken when the command
                // line was parsed (search_dirs). Libraries are looked up
                // before other scripts are read, so theirs have no effect.
                tok = self.read_output_format(&tok[1..]);
            } else if let [b"ENTRY", b"(", name, b")", rest @ ..] = tok {
                if !self.ctx.args.entry_is_set {
                    self.ctx.args.entry = unquote(name).to_vec();
                }
                tok = rest;
            } else if t == b"SECTIONS" {
                tok = self.read_sections(&tok[1..]);
            } else if t == b"VERSION" {
                tok = self.skip(&tok[1..], "{");
                tok = self.read_version_script(tok);
                tok = self.skip(tok, "}");
            } else if t == b"PROVIDE" || t == b"PROVIDE_HIDDEN" {
                if self.ctx.args.relocatable {
                    self.error(t, "not supported with -r");
                }
                tok = self.skip(&tok[1..], "(");
                let Some(&name) = tok.first() else {
                    fatal!("{}: expected symbol name, but got EOF", self.mf.name.display());
                };
                if matches!(name, b"(" | b")" | b"=" | b";") {
                    self.error(name, "expected symbol name");
                }
                tok = self.skip(&tok[1..], "=");
                let (expr, rest) = self.parse_expr(tok);
                tok = self.skip(rest, ")");
                let sym = self.ctx.symbols.intern(unquote(name));
                self.ctx.provides.push(Provide { sym, expr, hidden: t == b"PROVIDE_HIDDEN" });
            } else if let [name, b"=", value, b";", rest @ ..] = tok {
                let name = unquote(name).to_vec();
                let value = DefsymValue::Symbol(unquote(value).to_vec());
                self.ctx.args.defsyms.push((name, value));
                tok = rest;
            } else if t == b";" {
                tok = &tok[1..];
            } else {
                self.error(t, "unknown linker script token");
            }
        }
    }

    fn read_version_script_commands<'t>(
        &mut self,
        mut tok: &'t [&'static [u8]],
        ver_str: &'static [u8],
        ver_idx: u16,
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
                    tok = self.skip(&tok[1..], "{");
                    tok =
                        self.read_version_script_commands(tok, ver_str, ver_idx, is_global, false);
                } else {
                    tok = self.skip(tok, "\"C++\"");
                    tok = self.skip(tok, "{");
                    tok = self.read_version_script_commands(tok, ver_str, ver_idx, is_global, true);
                }
                tok = self.skip(tok, "}");
                tok = self.skip(tok, ";");
                continue;
            }

            let idx = if is_global { ver_idx } else { VER_NDX_LOCAL as u16 };
            if t == b"*" {
                self.ctx.default_version = idx;
            } else {
                let pattern = unquote_pattern(t);
                self.ctx.version_patterns.push(VersionPattern {
                    pattern,
                    source: &self.mf.name,
                    ver_str,
                    ver_idx: idx,
                    is_cpp,
                });
            }

            tok = &tok[1..];
            if tok.first() == Some(&&b"}"[..]) {
                break;
            }
            tok = self.skip(tok, ";");
        }
        tok
    }

    fn read_version_script<'t>(&mut self, mut tok: &'t [&'static [u8]]) -> &'t [&'static [u8]] {
        let mut next_ver =
            VER_NDX_LAST_RESERVED as u16 + self.ctx.args.version_definitions.len() as u16 + 1;

        while let Some(&t) = tok.first() {
            if t == b"}" {
                break;
            }

            let (ver_str, ver_idx): (&'static [u8], u16) = if t == b"{" {
                (b"global", VER_NDX_GLOBAL as u16)
            } else {
                let idx = next_ver;
                next_ver += 1;
                self.ctx.args.version_definitions.push(t.into());
                tok = &tok[1..];
                (t, idx)
            };

            tok = self.skip(tok, "{");
            tok = self.read_version_script_commands(tok, ver_str, ver_idx, true, false);
            tok = self.skip(tok, "}");
            if let Some(&t) = tok.first()
                && t != b";"
            {
                // A parent version, e.g. `} VER_1.0;`
                tok = &tok[1..];
            }
            tok = self.skip(tok, ";");
        }
        tok
    }

    pub fn parse_version_script(&mut self) {
        let tokens = tokenize(self.mf);
        let tok = self.read_version_script(&tokens);
        if let Some(&t) = tok.first() {
            self.error(t, "trailing garbage token");
        }
    }

    fn read_dynamic_list_commands<'t>(
        &mut self,
        mut tok: &'t [&'static [u8]],
        result: &mut Vec<DynamicPattern>,
        is_cpp: bool,
    ) -> &'t [&'static [u8]] {
        while let Some(&t) = tok.first() {
            if t == b"}" {
                break;
            }

            if t == b"extern" {
                tok = &tok[1..];
                if tok.first() == Some(&&b"\"C\""[..]) {
                    tok = self.skip(&tok[1..], "{");
                    tok = self.read_dynamic_list_commands(tok, result, false);
                } else {
                    tok = self.skip(tok, "\"C++\"");
                    tok = self.skip(tok, "{");
                    tok = self.read_dynamic_list_commands(tok, result, true);
                }
                tok = self.skip(tok, "}");
                tok = self.skip(tok, ";");
                continue;
            }

            result.push(DynamicPattern {
                pattern: unquote_pattern(t),
                source: &self.mf.name,
                is_cpp,
            });
            tok = self.skip(&tok[1..], ";");
        }
        tok
    }

    pub fn parse_dynamic_list(&mut self) -> Vec<DynamicPattern> {
        let tokens = tokenize(self.mf);
        let mut result = Vec::new();

        let tok = self.skip(&tokens, "{");
        let tok = self.read_dynamic_list_commands(tok, &mut result, false);
        let tok = self.skip(tok, "}");
        let tok = self.skip(tok, ";");
        if let Some(&t) = tok.first() {
            self.error(t, "trailing garbage token");
        }
        result
    }

    /// Parses an expression supporting binary `+` and `-` chains.
    fn parse_expr<'t>(&self, tok: &'t [&'static [u8]]) -> (Expr, &'t [&'static [u8]]) {
        let (mut lhs, mut rest) = self.parse_primary(tok);
        while let Some(&op @ (b"+" | b"-")) = rest.first() {
            let (rhs, next) = self.parse_primary(&rest[1..]);
            lhs = if op == b"+" {
                Expr::Add(Box::new(lhs), Box::new(rhs))
            } else {
                Expr::Sub(Box::new(lhs), Box::new(rhs))
            };
            rest = next;
        }
        (lhs, rest)
    }

    /// Parses a primary term: `(expr)`, `ADDR(sec)`, `SIZEOF(sec)`, or an integer literal.
    fn parse_primary<'t>(&self, tok: &'t [&'static [u8]]) -> (Expr, &'t [&'static [u8]]) {
        let Some(&t) = tok.first() else {
            fatal!("{}: unexpected EOF in expression", self.mf.name.display());
        };

        if t == b"(" {
            let (expr, rest) = self.parse_expr(&tok[1..]);
            let rest = self.skip(rest, ")");
            return (expr, rest);
        }

        if t == b"ADDR" || t == b"SIZEOF" {
            let rest = self.skip(&tok[1..], "(");
            let Some(&sec) = rest.first() else {
                fatal!("{}: expected section name, but got EOF", self.mf.name.display());
            };
            if sec == b")" {
                self.error(sec, "expected section name");
            }
            let rest = self.skip(&rest[1..], ")");
            let name = unquote(sec);
            let expr = if t == b"ADDR" { Expr::Addr(name) } else { Expr::Sizeof(name) };
            return (expr, rest);
        }

        let (digits, radix) = match t.strip_prefix(b"0x").or_else(|| t.strip_prefix(b"0X")) {
            Some(hex) => (hex, 16),
            None => (t, 10),
        };
        if let Ok(s) = std::str::from_utf8(digits)
            && !s.starts_with('+')
            && let Ok(val) = u64::from_str_radix(s, radix)
        {
            return (Expr::Num(val), &tok[1..]);
        }

        self.error(t, "malformed expression");
    }
}

/// Whether a token is a number.
fn is_number(tok: &[u8]) -> bool {
    tok.first().is_some_and(u8::is_ascii_digit)
}

/// Parses a decimal or hexadecimal number.
fn parse_number(tok: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(tok).ok()?;
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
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

pub fn parse_dynamic_list<E: Target>(
    ctx: &mut Context<E>,
    mf: &'static MappedFile,
) -> Vec<DynamicPattern> {
    let mut rctx = ReaderContext::default();
    Script::new(ctx, &mut rctx, mf).parse_dynamic_list()
}
