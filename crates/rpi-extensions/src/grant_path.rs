//! Compare policy paths with the canonical identity retained at load time.
//! Never follow a policy alias or open a policy-supplied UNC path during lookup.
use std::borrow::Cow;
use std::path::Path;

#[cfg(not(windows))]
pub(crate) fn identity(path: &Path) -> Cow<'_, Path> {
    Cow::Borrowed(path)
}

// Use the exact OS string as the Windows key. Path equality would also fold
// dot segments and repeated separators in non-verbatim paths.
#[cfg(windows)]
pub(crate) fn identity(path: &Path) -> Cow<'_, std::ffi::OsStr> {
    windows_key(path.as_os_str())
}

#[cfg(any(windows, test))]
fn windows_key(path: &std::ffi::OsStr) -> Cow<'_, std::ffi::OsStr> {
    use std::ffi::{OsStr, OsString};
    let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return Cow::Borrowed(path);
    };
    // Verbatim paths can name files that ordinary Win32 paths cannot. Keep
    // those spellings distinct, including components with trailing dots/spaces.
    let ordinary = |part: &str| {
        if part.is_empty() || part.ends_with(['.', ' ']) || part.contains(['/', ':', '?', '*']) {
            return false;
        }
        // Even with a file extension, reserved device names are not regular
        // Win32 paths. Only an exact verbatim policy may match such a path.
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) && !matches!(
            stem.strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT")),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    };
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        if unc.split('\\').count() >= 3 && unc.split('\\').all(ordinary) {
            return Cow::Owned(OsString::from(format!(r"\\{unc}")));
        }
    } else if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && rest[1..].starts_with(r":\")
        && rest[3..].split('\\').all(ordinary)
    {
        return Cow::Borrowed(OsStr::new(rest));
    }
    Cow::Borrowed(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn key(path: &str) -> Cow<'_, OsStr> {
        windows_key(OsStr::new(path))
    }

    #[test]
    fn windows_drive_and_unc_prefixes_preserve_exact_identity() {
        let drive = key(r"\\?\C:\plugins\工具.dll");
        assert_eq!(drive, key(r"C:\plugins\工具.dll"));
        for other in [
            r"D:\plugins\工具.dll",
            r"C:\plugins\sub\..\工具.dll",
            r"C:\plugins\.\工具.dll",
            r"C:\plugins\\工具.dll",
            r"C:\Plugins\工具.dll",
            r"C:\plugins\工具.dll.other",
            r"\\.\C:\plugins\工具.dll",
            r"C:plugins\工具.dll",
        ] {
            assert_ne!(drive, key(other));
        }
        let share = key(r"\\?\UNC\server\share\tool.dll");
        assert_eq!(share, key(r"\\server\share\tool.dll"));
        assert_ne!(share, key(r"\\other\share\tool.dll"));
        assert_ne!(share, key(r"\\server\other\tool.dll"));
        for special in [
            r"C:\dir.\tool.dll",
            r"C:\dir \tool.dll",
            r"C:\tool.dll:stream",
            r"C:\plugins\con.dll",
            r"C:\plugins\Lpt¹.dll",
            r"GLOBALROOT\Device\tool.dll",
        ] {
            assert_ne!(key(special), key(&format!(r"\\?\{special}")));
        }
    }

    #[test]
    fn retained_identity_does_not_resolve_parent_traversal() {
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let dir = exe.parent().unwrap();
        // PathBuf::push can normalize '..' on Windows verbatim paths.
        let mut alias = dir.as_os_str().to_owned();
        for component in [
            OsStr::new(".."),
            dir.file_name().unwrap(),
            exe.file_name().unwrap(),
        ] {
            alias.push(std::path::MAIN_SEPARATOR_STR);
            alias.push(component);
        }
        assert_ne!(identity(Path::new(&alias)), identity(&exe));
    }
}
