//! Lexical path manipulation, which doesn't consult the file system.

/// Normalizes a path lexically, resolving `.` and `..` components without
/// consulting the file system.
pub fn path_clean(path: &str) -> String {
    clean_path(std::path::Path::new(path)).to_string_lossy().into_owned()
}

/// The bytes of a path, as the file system and Mach-O load commands
/// hold them.
pub fn path_bytes(path: &std::path::Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

/// Normalizes an OS path without resolving symlinks.
pub fn clean_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::RootDir) => {}
                None | Some(Component::ParentDir | Component::Prefix(_)) => out.push(".."),
                _ => {
                    out.pop();
                }
            },
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from(".") } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_paths() {
        for (input, expected) in [
            ("a/./b/../c", "a/c"),
            ("/a/../..", "/"),
            ("../a", "../a"),
            ("../../a/b", "../../a/b"),
            ("a/../../b", "../b"),
            ("a/b/../../../c", "../c"),
            ("..", ".."),
            ("/..", "/"),
        ] {
            let expected = expected.replace('/', std::path::MAIN_SEPARATOR_STR);
            assert_eq!(path_clean(input), expected, "{input}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn clean_windows_paths() {
        for (input, expected) in [
            (r"C:..\foo", r"C:..\foo"),
            (r"C:a\..\..\b", r"C:..\b"),
            (r"C:..", r"C:.."),
            (r"C:\..", r"C:\"),
            (r"C:\a\..\..", r"C:\"),
            (r"\\server\share\a\..\..", r"\\server\share\"),
        ] {
            assert_eq!(path_clean(input), expected, "{input}");
        }
    }
}
