//! Symbol name demangling for diagnostics and for matching `extern "C++"`
//! patterns in version scripts and dynamic lists.

/// Demangles an Itanium C++ ABI symbol name, if `name` is one the
/// demangler reads: its identifiers are ASCII, so a name with other
/// bytes stays as it is.
///
/// Special names are spelled the way GNU c++filt spells them (e.g.
/// `vtable for Foo`), since version scripts written for GNU ld and lld
/// match against that spelling, as in `extern "C++" { vtable*Foo*; }`.
pub fn demangle_cpp(name: &[u8]) -> Option<String> {
    if !name.starts_with(b"_Z") {
        return None;
    }
    let s = cpp_demangle::Symbol::new(name).ok()?.demangle().ok()?;
    Some(gnu_special_name(name, &s).unwrap_or(s))
}

/// Rewrites the special names that cpp_demangle spells differently from
/// GNU c++filt, or returns None if `s` is not one of them.
fn gnu_special_name(name: &[u8], s: &str) -> Option<String> {
    // cpp_demangle writes all thunks as `{virtual override thunk(OFFSETS,
    // FUNC)}`, where each offset is `{offset(N)}` or `{virtual offset(N, M)}`.
    let (gnu, open, num_offsets) = match name.get(2..4)? {
        b"TV" => ("vtable for", "{vtable(", 0),
        b"TT" => ("VTT for", "{vtt(", 0),
        b"Th" => ("non-virtual thunk to", "{virtual override thunk(", 1),
        b"Tv" => ("virtual thunk to", "{virtual override thunk(", 1),
        b"Tc" => ("covariant return thunk to", "{virtual override thunk(", 2),
        _ => return None,
    };
    let mut rest = s.strip_prefix(open)?.strip_suffix(")}")?;
    for _ in 0..num_offsets {
        rest = rest.split_once("}, ")?.1;
    }
    Some(format!("{gnu} {rest}"))
}

/// Demangles a Rust symbol name in either the legacy or the v0 scheme.
/// Crate disambiguator hashes are omitted, as rustc's own tools do.
pub fn demangle_rust(name: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(name).ok()?;
    if let Ok(sym) = rustc_demangle::try_demangle(name) {
        return Some(format!("{sym:#}"));
    }

    // A legacy name may be followed by characters that aren't part of the
    // mangling, as in `_ZN2ns7versionEv`, which is `ns::version` and a
    // trailing `v`. Demangle the path and keep the rest as it is.
    let end = legacy_path_end(name)?;
    let sym = rustc_demangle::try_demangle(&name[..end]).ok()?;
    Some(format!("{sym:#}{}", &name[end..]))
}

/// The end of the legacy-mangled path `_ZN<len><ident>...E` at the start
/// of `name`, if there is one.
fn legacy_path_end(name: &str) -> Option<usize> {
    let mut rest = name.strip_prefix("_ZN")?;
    loop {
        if rest.starts_with('E') {
            return Some(name.len() - rest.len() + 1);
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let len: usize = rest[..digits].parse().ok()?;
        if len == 0 {
            return None;
        }
        rest = rest.get(digits.checked_add(len)?..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpp_special_names_match_gnu() {
        let cases: &[(&[u8], &str)] = &[
            (b"_ZTVN4grpc8internal13ClientReactorE", "vtable for grpc::internal::ClientReactor"),
            (b"_ZTTN3foo3BarE", "VTT for foo::Bar"),
            (b"_ZTIN3foo3BarE", "typeinfo for foo::Bar"),
            (b"_ZThn8_N3foo3Bar1fEv", "non-virtual thunk to foo::Bar::f()"),
            (b"_ZTv0_n24_N3foo3Bar1fEv", "virtual thunk to foo::Bar::f()"),
            (b"_ZTch0_h8_N3foo3Bar1fEv", "covariant return thunk to foo::Bar::f()"),
            (b"_ZN3foo3Bar1fEv", "foo::Bar::f()"),
        ];
        for (mangled, expected) in cases {
            assert_eq!(demangle_cpp(mangled).as_deref(), Some(*expected));
        }
    }

    #[test]
    fn rust_legacy_with_suffix() {
        assert_eq!(demangle_rust(b"_ZN2ns7versionEv").as_deref(), Some("ns::versionv"));
        assert_eq!(demangle_rust(b"_ZN3foo3barE").as_deref(), Some("foo::bar"));
        assert_eq!(demangle_rust(b"_ZN3foo").as_deref(), None);
        assert_eq!(demangle_rust(b"main"), None);
    }

    #[test]
    fn rust_legacy_length_overflow() {
        // Adding the digit count to this length wraps to zero, so an
        // unchecked parser would keep visiting the same identifier.
        let len = usize::MAX - usize::MAX.ilog10() as usize;
        let name = format!("_ZN{len}E");
        assert_eq!(demangle_rust(name.as_bytes()), None);
    }
}
