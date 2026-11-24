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
                None | Some(Component::ParentDir) => out.push(".."),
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

    /// mold hands `clean_path`'s result to the file system and to log
    /// messages, so it renders in the host's separators: `a/c` on Unix,
    /// `a\c` on Windows. The expectations are spelled the way the host
    /// spells them, which keeps what the function is for - the lexical
    /// removal of `.` and `..` - under test on every host.
    fn host(path: &str) -> String {
        path.replace('/', std::path::MAIN_SEPARATOR_STR)
    }

    #[test]
    fn clean_paths() {
        assert_eq!(path_clean("a/./b/../c"), host("a/c"));
        assert_eq!(path_clean("/a/../.."), host("/"));
        assert_eq!(path_clean("../a"), host("../a"));
        assert_eq!(path_clean("../../a/b"), host("../../a/b"));
        assert_eq!(path_clean("a/../../b"), host("../b"));
        assert_eq!(path_clean("a/b/../../../c"), host("../c"));
        assert_eq!(path_clean(".."), "..");
        assert_eq!(path_clean("/.."), host("/"));
    }
}
