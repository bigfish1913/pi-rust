//! A single replaceable image per source. Workers keep their own hard link,
//! so replacing the cache entry never changes an already loaded image.

use super::FileVersion;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) struct ImageCache(PathBuf);

impl ImageCache {
    pub(super) fn new(root: PathBuf) -> Option<Self> {
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        let meta = fs::symlink_metadata(&root).ok()?;
        (meta.is_dir() && private(&meta)).then_some(Self(root))
    }

    fn entry(&self, identity: &Path) -> PathBuf {
        let key = Sha256::digest(identity.as_os_str().as_bytes());
        self.0.join(format!("{key:x}.image"))
    }

    pub(super) fn link(&self, identity: &Path, module: &Path, version: FileVersion) -> bool {
        // Pin the inode before checking it. A concurrent upgrade can replace
        // the directory entry while we compare the two files.
        let entry = self.entry(identity);
        if !fs::symlink_metadata(&entry).is_ok_and(|m| m.is_file() && private(&m))
            || fs::hard_link(entry, module).is_err()
        {
            return false;
        }
        // The caller drops the entire stage on any failure.
        matches_source(identity, module, version).unwrap_or(false)
    }

    pub(super) fn publish(&self, identity: &Path, module: &Path) -> io::Result<()> {
        // Only called after checking the opt-in marker on the staged image.
        let pending = tempfile::tempdir_in(&self.0)?;
        let candidate = pending.path().join("image");
        fs::set_permissions(module, fs::Permissions::from_mode(0o500))?;
        fs::hard_link(module, &candidate)?;
        fs::rename(candidate, self.entry(identity))
    }
}

fn private(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

fn matches_source(identity: &Path, module: &Path, version: FileVersion) -> io::Result<bool> {
    let meta = fs::symlink_metadata(module)?;
    if !meta.is_file() || !private(&meta) || meta.mode() & 0o200 != 0 || meta.len() != version.size
    {
        return Ok(false);
    }
    // The path hash is only an index. Compare all bytes even if the source
    // was replaced with the same size and timestamp.
    let mut source = fs::File::open(identity)?;
    let mut cached = fs::File::open(module)?;
    let mut left = [0; 16384];
    let mut right = [0; 16384];
    let mut remaining = version.size;
    while remaining != 0 {
        let n = remaining.min(left.len() as u64) as usize;
        source.read_exact(&mut left[..n])?;
        remaining -= n as u64;
        cached.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
    Ok(FileVersion::read(identity)? == version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn reject_aliased_or_non_private_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let alias = dir.path().join("alias");
        assert!(ImageCache::new(root.clone()).is_some());
        symlink(&root, &alias).unwrap();
        assert!(ImageCache::new(alias).is_none());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ImageCache::new(root).is_none());
    }

    #[test]
    fn same_length_different_bytes_are_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let module = dir.path().join("module");
        fs::write(&source, b"current").unwrap();
        fs::write(&module, b"retired").unwrap();
        let cache = ImageCache::new(dir.path().join("cache")).unwrap();
        cache.publish(&source, &module).unwrap();
        let version = FileVersion::read(&source).unwrap();
        assert!(!cache.link(&source, &dir.path().join("pinned"), version));
    }
}
