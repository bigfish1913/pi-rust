//! User policies commonly contain `C:\...` while the Windows loader retains
//! the verbatim spelling returned by `canonicalize`. Compare only spellings
//! of the same absolute path. Never resolve a different policy target.
use std::path::{Path, PathBuf};

#[cfg(not(windows))]
pub(crate) fn matches(canonical: &Path, candidate: &Path) -> bool {
    canonical == candidate
}

/// Compare to a retained canonical spelling without opening an untrusted
/// caller-supplied path. Only verbatim drive and UNC prefixes can differ.
#[cfg(windows)]
pub(crate) fn matches(canonical: &Path, candidate: &Path) -> bool {
    if canonical == candidate {
        return true;
    }
    if candidate.is_absolute() {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = canonical.components().next() {
            if matches!(
                prefix.kind(),
                Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..)
            ) {
                if let Some(raw) = canonical.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
                    return match raw.strip_prefix(r"UNC\") {
                        Some(unc) => PathBuf::from(format!(r"\\{unc}")) == candidate,
                        None => Path::new(raw) == candidate,
                    };
                }
            }
        }
    }
    false
}

pub(crate) fn identity(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if path.is_absolute() {
        if let Ok(canonical) = path.canonicalize() {
            if matches(&canonical, path) {
                return canonical;
            }
        }
    }
    path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_and_parent_aliases_do_not_turn_into_canonical_grants() {
        let path = Path::new("relative-plugin.dll");
        assert_eq!(identity(path), path);
        assert!(matches(path, path));
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let dir = exe.parent().unwrap();
        // PathBuf::push normalizes parent components on verbatim Windows paths.
        // Construct the exact spelling an untrusted JSON caller would provide.
        let mut raw = dir.as_os_str().to_owned();
        raw.push(std::path::MAIN_SEPARATOR_STR);
        raw.push("..");
        raw.push(std::path::MAIN_SEPARATOR_STR);
        raw.push(dir.file_name().unwrap());
        raw.push(std::path::MAIN_SEPARATOR_STR);
        raw.push(exe.file_name().unwrap());
        let alias = PathBuf::from(raw);
        assert_ne!(alias.as_os_str(), exe.as_os_str());
        assert_ne!(identity(&alias), exe);
        assert_eq!(identity(&exe), exe);
    }
    #[cfg(windows)]
    #[test]
    fn ordinary_drive_path_matches_the_retained_executable() {
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let raw = exe.to_str().unwrap();
        let ordinary = Path::new(raw.strip_prefix(r"\\?\").unwrap_or(raw));
        assert_eq!(identity(ordinary), exe);
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_prefix_comparison_preserves_share_drive_and_file_identity() {
    let drive = Path::new(r"\\?\C:\fixture\echo.exe");
    assert!(matches(drive, Path::new(r"C:\fixture\echo.exe")));
    assert!(!matches(drive, Path::new(r"D:\fixture\echo.exe")));
    assert!(!matches(drive, Path::new(r"C:\fixture\sub\..\echo.exe")));
    assert!(!matches(drive, Path::new(r"C:\fixture\echo.exe.other")));
    let share = Path::new(r"\\?\UNC\server\plugins\example.dll");
    assert!(matches(share, Path::new(r"\\server\plugins\example.dll")));
    assert!(!matches(share, Path::new(r"\\other\plugins\example.dll")));
}
