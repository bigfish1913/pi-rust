//! Native resource snapshots and publication of verified release content.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const RECEIPTS: &str = "resource-receipts.json";
const JOURNAL: &str = "resource-transaction.json";
const LEASE: &str = ".resource-lease";
const MAX_META: usize = 256 * 1024;
const MAX_FILES: usize = 2048;
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Static protocol description only: never resolves a root or opens metadata.
pub(crate) fn capabilities() -> Value {
    json!({"version":1,"command":"resource","commands":{"package":"package","skill":"skill","extension":"extension"},
        "recoveryCommand":["package","recover"],"kinds":["package","skill","extension"],
        "scopes":["project","global"],"explicitScopeRequired":true,
        "operations":["list","inspect","install","update","reinstall","remove","recover"],
        "localSnapshotsOnly":true,"build":false,"network":false,"hotApply":false,
        "bounds":{"maxMetadataBytes":MAX_META,"maxResultBytes":MAX_META,"maxResourcesPerScope":128,
            "maxInventoryEntries":MAX_FILES,"maxDepth":32,"maxFileBytes":MAX_FILE,"maxTotalBytes":MAX_BYTES}})
}

type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    Project,
    Global,
}
impl Scope {
    pub fn is_project(&self) -> bool {
        *self == Self::Project
    }
    pub fn root(self, home: &crate::config::AgentHome, cwd: &Path) -> Result<PathBuf> {
        let logical = match self {
            Self::Project => cwd.join(".rpi"),
            Self::Global => home.root().map_err(err)?,
        };
        resolve_scope_root(&logical)
    }
}

/// Resolve only the external prefix of an owned scope root.
///
/// The root itself is deliberately appended after canonicalization so a link
/// at `.rpi`/`agent` remains visible to `checked_path`. Missing parents are
/// represented by a tail appended to the nearest existing parent; this is
/// path resolution only and never creates directories or reads metadata files.
fn resolve_scope_root(root: &Path) -> Result<PathBuf> {
    if !root.is_absolute() {
        return Err("resource root must be absolute".into());
    }
    if root.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("resource path traversal".into());
    }
    let Some(name) = root.file_name() else {
        // A filesystem root has no external prefix to resolve.
        checked_path(root)?;
        return Ok(root.to_path_buf());
    };
    #[cfg(windows)]
    checked_scope_tail_component(name)?;
    let mut parent = root.parent().ok_or("resource root has no parent")?;
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(parent) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(
                    parent
                        .file_name()
                        .ok_or("resource root has no existing parent")?
                        .to_os_string(),
                );
                parent = parent
                    .parent()
                    .ok_or("resource root has no existing parent")?;
            }
            Err(e) => {
                return Err(format!(
                    "checking resource root parent {}: {e}",
                    parent.display()
                ))
            }
        }
    }
    let mut resolved = fs::canonicalize(parent).map_err(err)?;
    for component in missing.into_iter().rev() {
        #[cfg(windows)]
        checked_scope_tail_component(&component)?;
        resolved.push(component);
    }
    resolved.push(name);
    checked_path(&resolved)?;
    Ok(resolved)
}

#[cfg(windows)]
fn checked_scope_tail_component(component: &std::ffi::OsStr) -> Result<()> {
    let name = component
        .to_str()
        .ok_or("non-UTF-8 resource scope component")?;
    // canonicalize returns an extended-length path. Appending a DOS name
    // with trailing dots/spaces, a device name, or an ADS suffix could then
    // address a different directory than loaders using the original path.
    if name.ends_with(['.', ' ']) || name.contains(':') {
        return Err("ambiguous Windows resource scope component".into());
    }
    reserved_identity(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Package,
    Skill,
    Extension,
}
impl Kind {
    fn parse(s: &str) -> Result<Self> {
        match s {
            "package" => Ok(Self::Package),
            "skill" | "skills" => Ok(Self::Skill),
            "extension" => Ok(Self::Extension),
            _ => Err("kind must be package, skill or extension".into()),
        }
    }
    fn command(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Skill => "skill",
            Self::Extension => "extension",
        }
    }
    fn dir(self) -> &'static str {
        match self {
            Self::Package => "packages",
            Self::Skill => "skills",
            Self::Extension => "extensions",
        }
    }
    fn target(self, name: &str) -> PathBuf {
        Path::new(self.dir()).join(if self == Self::Extension {
            format!("{name}.{}", std::env::consts::DLL_EXTENSION)
        } else {
            name.into()
        })
    }
}
fn identifier(s: &str) -> Result<()> {
    if s.is_empty()
        || s.len() > 96
        || !s.as_bytes()[0].is_ascii_alphanumeric()
        || !s
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        || s.ends_with('.')
    {
        return Err("invalid resource identity (portable ASCII name required)".into());
    }
    reserved_identity(s)
}

// Existing native link records allow leading '_' and '.', unlike new managed
// identities. Accept that grammar only for safe on-disk package components.
fn legacy_package_identity(s: &str) -> Result<()> {
    if !crate::packages::valid_name(s) {
        return Err("invalid native package identity".into());
    }
    relative(Path::new(s))?;
    reserved_identity(s)
}

fn reserved_identity(s: &str) -> Result<()> {
    let stem = s.split('.').next().unwrap().to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
    {
        return Err("reserved resource identity".into());
    }
    Ok(())
}
fn relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("unsafe relative resource path".into());
    }
    for part in path {
        let s = part.to_str().ok_or("non-UTF-8 resource path")?;
        if s.len() > 128 || s.contains([':', '\\']) || s.ends_with(['.', ' ']) {
            return Err("unsafe resource filename".into());
        }
    }
    Ok(())
}
fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink() || meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}
/// Validate every existing ancestor too, including Windows junctions.
pub(crate) fn checked_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err("resource path must be absolute".into());
    }
    let mut current = PathBuf::new();
    for c in path.components() {
        if matches!(c, Component::ParentDir) {
            return Err("resource path traversal".into());
        }
        current.push(c);
        // Prefix alone is not an addressable ancestor (notably `\\\\?\\C:`).
        // Inspect the filesystem root once RootDir has made it absolute.
        if matches!(c, Component::Prefix(_)) || !current.is_absolute() {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(m) if is_link(&m) => {
                return Err(format!(
                    "links/reparse points are not owned resource paths: {}",
                    current.display()
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "checking resource ancestor {}: {e}",
                    current.display()
                ))
            }
        }
    }
    Ok(())
}
fn read_bytes(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    checked_path(path)?;
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(err(e)),
    };
    if !file.metadata().map_err(err)?.is_file() {
        return Err("resource metadata is not a regular file".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(err)?;
    if bytes.len() > limit {
        return Err(format!("resource metadata exceeds {limit} bytes"));
    }
    Ok(Some(bytes))
}
fn read_json<T: for<'a> Deserialize<'a> + Default>(path: &Path) -> Result<T> {
    match read_bytes(path, MAX_META)? {
        None => Ok(T::default()),
        Some(b) => {
            serde_json::from_slice(&b).map_err(|e| format!("invalid {}: {e}", path.display()))
        }
    }
}
fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    let b = serde_json::to_vec_pretty(value).map_err(err)?;
    if b.len() > MAX_META {
        Err("resource metadata/output exceeds 256 KiB".into())
    } else {
        Ok(b)
    }
}

/// Stable lock inode: never removed, no PID heuristics, no blocking wait.
#[derive(Debug)]
pub struct Lease {
    _file: File,
}
#[derive(Debug)]
enum LeaseError {
    Contended,
    Other(String),
}
impl From<String> for LeaseError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}
impl From<LeaseError> for String {
    fn from(error: LeaseError) -> Self {
        match error {
            LeaseError::Contended => {
                "resource scope is in use (host or mutation lease); retry after owners exit".into()
            }
            LeaseError::Other(e) => format!("resource lease error: {e}"),
        }
    }
}
fn lock_error(error: std::io::Error) -> LeaseError {
    let busy = fs2::lock_contended_error();
    if error.raw_os_error().is_some() && error.raw_os_error() == busy.raw_os_error() {
        LeaseError::Contended
    } else {
        LeaseError::Other(error.to_string())
    }
}
impl Lease {
    fn acquire(
        root: &Path,
        exclusive: bool,
        create: bool,
    ) -> std::result::Result<Option<Self>, LeaseError> {
        Self::acquire_named(root, LEASE, exclusive, create)
    }

    fn acquire_named(
        root: &Path,
        name: &str,
        exclusive: bool,
        create: bool,
    ) -> std::result::Result<Option<Self>, LeaseError> {
        checked_path(root)?;
        if create {
            fs::create_dir_all(root).map_err(err)?;
        }
        let path = root.join(name);
        checked_path(&path)?;
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(LeaseError::Other(err(e))),
        };
        let result = if exclusive {
            fs2::FileExt::try_lock_exclusive(&file)
        } else {
            fs2::FileExt::try_lock_shared(&file)
        };
        result.map_err(lock_error)?;
        Ok(Some(Self { _file: file }))
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self._file);
    }
}
pub(crate) fn mutation_lease(root: &Path) -> Result<Lease> {
    let lease = Lease::acquire(root, true, true)?.ok_or("missing resource lease")?;
    ensure_complete(root)?;
    Ok(lease)
}

/// Hold a shared resource lease while updating native package metadata. Native
/// package installation is append/version based and therefore safe alongside
/// live hosts, but it must still exclude resource mutations that could race
/// with the registry/receipt ownership checks.
pub(crate) fn shared_lease(root: &Path) -> Result<Lease> {
    let lease = Lease::acquire(root, false, true)?.ok_or("missing resource lease")?;
    ensure_complete(root)?;
    Ok(lease)
}

fn ensure_complete(root: &Path) -> Result<()> {
    if read_bytes(&root.join(JOURNAL), MAX_META)?.is_some() {
        return Err(
            "incomplete resource transaction; run rpi package recover with this scope".into(),
        );
    }
    Ok(())
}
pub(crate) fn host_leases(cwd: &Path) -> Result<Arc<Vec<Lease>>> {
    host_leases_for(&crate::config::AgentHome::process(), cwd)
}

pub(crate) fn host_leases_for(
    home: &crate::config::AgentHome,
    cwd: &Path,
) -> Result<Arc<Vec<Lease>>> {
    resource_roots(home, cwd)?
        .iter()
        .map(|root| shared_lease(root))
        .collect::<Result<Vec<_>>>()
        .map(Arc::new)
}

pub(crate) fn session_startup_leases(
    home: &crate::config::AgentHome,
    cwd: &Path,
    skip_missing_project: bool,
) -> Result<(Arc<Vec<Lease>>, Vec<Lease>)> {
    if skip_missing_project {
        let project = Scope::Project.root(home, cwd)?;
        if fs::symlink_metadata(project).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            let global = Scope::Global.root(home, cwd)?;
            return Ok((
                Arc::new(vec![shared_lease(&global)?]),
                vec![publication_read_lease(&global)?],
            ));
        }
    }
    Ok((
        host_leases_for(home, cwd)?,
        startup_publication_leases(home, cwd)?,
    ))
}

fn resource_roots(home: &crate::config::AgentHome, cwd: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = vec![
        Scope::Project.root(home, cwd)?,
        Scope::Global.root(home, cwd)?,
    ];
    roots.sort();
    roots.dedup();
    Ok(roots)
}

fn publication_lease(root: &Path, exclusive: bool, create: bool) -> Result<Option<Lease>> {
    Lease::acquire_named(
        root,
        crate::install::NATIVE_PACKAGES_LOCK_FILE,
        exclusive,
        create,
    )
    .map_err(Into::into)
}

pub(crate) fn publication_read_lease(root: &Path) -> Result<Lease> {
    let lease = publication_lease(root, false, true)?.ok_or("missing resource publication lock")?;
    ensure_complete(root)?;
    Ok(lease)
}

// Startup takes a short read guard while resolving and loading resources. Active
// sessions retain only the lifetime guards that protect existing resource bytes.
pub(crate) fn startup_publication_leases(
    home: &crate::config::AgentHome,
    cwd: &Path,
) -> Result<Vec<Lease>> {
    resource_roots(home, cwd)?
        .iter()
        .map(|root| publication_read_lease(root))
        .collect()
}
fn observation_lease(root: &Path) -> Result<(Option<Lease>, bool)> {
    // Retain the idle exclusive probe, or a shared lease alongside hosts.
    // A mutator's exclusive lease refuses both; no unguarded half-state read.
    match Lease::acquire(root, true, false) {
        Ok(lease) => Ok((lease, false)),
        Err(LeaseError::Contended) => Ok((Lease::acquire(root, false, false)?, true)),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ResourceFile {
    path: PathBuf,
    bytes: u64,
    sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Inventory {
    files: Vec<ResourceFile>,
    directories: Vec<PathBuf>,
    sha256: String,
}
#[derive(Default)]
struct InventoryBudget {
    entries: usize,
    bytes: u64,
}
fn inventory(path: &Path) -> Result<Inventory> {
    inventory_bounded(path, &mut InventoryBudget::default())
}
fn inventory_bounded(path: &Path, budget: &mut InventoryBudget) -> Result<Inventory> {
    checked_path(path)?;
    let mut files = Vec::new();
    let mut directories = Vec::new();
    fn walk(
        root: &Path,
        path: &Path,
        files: &mut Vec<ResourceFile>,
        dirs: &mut Vec<PathBuf>,
        budget: &mut InventoryBudget,
        depth: usize,
    ) -> Result<()> {
        if depth > 32 {
            return Err("resource recursion depth exceeds 32".into());
        }
        if budget.entries >= MAX_FILES {
            return Err("resource inventory exceeds 2048 entries".into());
        }
        budget.entries += 1;
        let meta = fs::symlink_metadata(path).map_err(err)?;
        if is_link(&meta) {
            return Err(format!(
                "resource link/reparse point rejected: {}",
                path.display()
            ));
        }
        let rel = path.strip_prefix(root).map_err(err)?;
        if !rel.as_os_str().is_empty() {
            relative(rel)?;
        }
        if meta.is_dir() {
            if !rel.as_os_str().is_empty() {
                dirs.push(rel.to_path_buf());
            }
            let remaining = MAX_FILES - budget.entries;
            let mut entries = Vec::new();
            for entry in fs::read_dir(path).map_err(err)?.take(remaining + 1) {
                if entries.len() == remaining {
                    return Err("resource directory exceeds remaining entry budget".into());
                }
                entries.push(entry.map_err(err)?);
            }
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                walk(root, &e.path(), files, dirs, budget, depth + 1)?;
            }
        } else if meta.is_file() {
            if meta.len() > MAX_FILE || budget.bytes + meta.len() > MAX_BYTES {
                return Err("resource files exceed byte limit (64 MiB/file, 256 MiB total)".into());
            }
            let mut input = File::open(path).map_err(err)?;
            let mut hash = Sha256::new();
            let mut size = 0;
            let mut buf = [0; 16384];
            loop {
                let n = input.read(&mut buf).map_err(err)?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                budget.bytes += n as u64;
                if size > MAX_FILE || budget.bytes > MAX_BYTES {
                    return Err("resource changed/exceeded byte limit".into());
                }
                hash.update(&buf[..n]);
            }
            if size != meta.len() {
                return Err("resource changed while reading".into());
            }
            files.push(ResourceFile {
                path: if rel.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    rel.into()
                },
                bytes: size,
                sha256: format!("{:x}", hash.finalize()),
            });
        } else {
            return Err("special resource file rejected".into());
        }
        Ok(())
    }
    walk(path, path, &mut files, &mut directories, budget, 0)?;
    let sha256 = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(&files, &directories)).map_err(err)?)
    );
    Ok(Inventory {
        files,
        directories,
        sha256,
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    kind: Kind,
    name: String,
    source: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release: Option<String>,
    version: Option<String>,
    target: PathBuf,
    inventory: Inventory,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipts {
    #[serde(default)]
    resources: Vec<Receipt>,
}
fn receipts(root: &Path) -> Result<Receipts> {
    let r: Receipts = read_json(&root.join(RECEIPTS))?;
    let mut keys = BTreeSet::new();
    if r.resources.len() > 128 {
        return Err("resource receipts exceed 128 resources per scope".into());
    }
    for item in &r.resources {
        identifier(&item.name)?;
        if item.version.as_ref().is_some_and(|v| {
            v.trim().is_empty() || v.len() > 128 || v.chars().any(char::is_control)
        }) {
            return Err("invalid resource receipt version".into());
        }
        if item.target != item.kind.target(&item.name)
            || !item.source.is_absolute()
            || !keys.insert(item.target.to_string_lossy().to_ascii_lowercase())
        {
            return Err("unsafe/duplicate resource receipt".into());
        }
        checked_path(&root.join(&item.target))?;
        if item.inventory.files.len() + item.inventory.directories.len() > MAX_FILES {
            return Err("oversized receipt inventory".into());
        }
        for file in &item.inventory.files {
            if file.path != Path::new(".") {
                relative(&file.path)?;
            }
        }
        for dir in &item.inventory.directories {
            relative(dir)?;
        }
    }
    Ok(r)
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Packages {
    #[serde(default)]
    packages: Vec<crate::packages::ProjectPackage>,
}
fn packages(root: &Path) -> Result<Packages> {
    let p: Packages = read_json(&root.join("packages.json"))?;
    let mut names = BTreeSet::new();
    for item in &p.packages {
        legacy_package_identity(&item.name)?;
        if !names.insert(item.name.to_ascii_lowercase()) {
            return Err("duplicate native package identity".into());
        }
        let mut artifacts = BTreeSet::new();
        for a in &item.artifacts {
            relative(Path::new(a))?;
            reserved_identity(a)?;
            if Path::new(a).components().count() != 1 || !artifacts.insert(a.to_ascii_lowercase()) {
                return Err("unsafe/duplicate native artifact".into());
            }
        }
    }
    Ok(p)
}
// Match Cargo's hyphen/underscore aliases when comparing installer ownership.
fn same_install_extension_name(left: &str, right: &str) -> bool {
    crate::install::normalize_name(left) == crate::install::normalize_name(right)
}

fn legacy_extension_matches_path(
    package: &crate::install::InstalledNativePackage,
    path: &Path,
) -> bool {
    package.artifacts.is_empty()
        && crate::install::is_dynamic_library(path)
        && crate::install::normalized_library_stem(path)
            .is_some_and(|stem| stem == crate::install::normalize_name(&package.name))
}

pub(crate) fn legacy_unowned(root: &Path, kind: &str, name: &str) -> Result<()> {
    let kind = Kind::parse(kind)?;
    if let Some(receipt) = receipts(root)?.resources.into_iter().find(|receipt| {
        let matches = match kind {
            Kind::Extension => same_install_extension_name(&receipt.name, name),
            _ => receipt.name.eq_ignore_ascii_case(name),
        };
        receipt.kind == kind && matches
    }) {
        if kind == Kind::Extension {
            return Err(format!(
                "extension {} is a managed snapshot; use rpi extension remove {} --scope global before installing it as a native package",
                receipt.name, receipt.name,
            ));
        }
        return Err(format!(
            "resource is a managed snapshot; use rpi {} update/remove with --scope",
            kind.command()
        ));
    }
    if kind == Kind::Package {
        legacy_package_identity(name)?;
        let package = root.join(kind.target(name));
        legacy_unowned_targets(root, &[package.clone(), package.join("extensions")])?;
    }
    Ok(())
}
fn path_identity(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(err)?.join(path)
    };
    checked_path(&path)?;
    // Existing components are canonicalized; absent leaves still compare by
    // their absolute addressed path. Reparse paths are rejected, not followed.
    let mut ancestor = path.as_path();
    let mut tail = Vec::new();
    while !ancestor.try_exists().map_err(err)? {
        tail.push(
            ancestor
                .file_name()
                .ok_or("no path ancestor")?
                .to_os_string(),
        );
        ancestor = ancestor.parent().ok_or("no path ancestor")?;
    }
    let mut identity = fs::canonicalize(ancestor).map_err(err)?;
    for component in tail.into_iter().rev() {
        identity.push(component);
    }
    if cfg!(windows) {
        Ok(PathBuf::from(identity.to_string_lossy().to_lowercase()))
    } else {
        Ok(identity)
    }
}
pub(crate) fn resource_owned_names(root: &Path, kind: &str) -> Result<BTreeSet<String>> {
    let kind = Kind::parse(kind)?;
    Ok(receipts(root)?
        .resources
        .into_iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.name)
        .collect())
}
pub(crate) fn legacy_unowned_targets(root: &Path, targets: &[PathBuf]) -> Result<()> {
    let targets = targets
        .iter()
        .map(|t| path_identity(t))
        .collect::<Result<Vec<_>>>()?;
    for r in receipts(root)?.resources {
        let owned = path_identity(&root.join(&r.target))?;
        if targets.iter().any(|t| t == &owned || t.starts_with(&owned)) {
            return Err(
                "target belongs to a managed snapshot; refusing legacy replacement/removal".into(),
            );
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    target: PathBuf,
    old: Option<Inventory>,
    new: Option<Inventory>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    directory: String,
    changes: Vec<Change>,
}
fn transaction_target(p: &Path) -> Result<()> {
    relative(p)?;
    if p == Path::new(RECEIPTS) || p == Path::new("packages.json") {
        return Ok(());
    }
    let parts = p
        .iter()
        .map(|p| p.to_str().ok_or("non-UTF8 target"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if parts.len() != 2 || !matches!(parts[0], "packages" | "skills" | "extensions") {
        return Err("unsafe transaction target".into());
    }
    identifier(parts[1])
}
fn remove_path(path: &Path) -> Result<()> {
    checked_path(path)?;
    let m = fs::symlink_metadata(path).map_err(err)?;
    if m.is_dir() {
        fs::remove_dir_all(path).map_err(err)
    } else if m.is_file() {
        fs::remove_file(path).map_err(err)
    } else {
        Err("unsafe removal".into())
    }
}
fn rollback(root: &Path, j: &Journal) -> Result<()> {
    let dir = root.join(&j.directory);
    checked_path(&dir)?;
    // Validate the complete recovery plan before changing any file.
    for (i, c) in j.changes.iter().enumerate() {
        transaction_target(&c.target)?;
        let target = root.join(&c.target);
        let backup = dir.join(format!("old-{i}"));
        if backup.try_exists().map_err(err)? {
            if Some(inventory(&backup)?) != c.old {
                return Err("transaction backup changed; manual recovery required".into());
            }
            if target.try_exists().map_err(err)? && Some(inventory(&target)?) != c.new {
                return Err("transaction target changed; refusing recovery deletion".into());
            }
        } else if target.try_exists().map_err(err)? {
            let observed = inventory(&target)?;
            if c.old.as_ref() != Some(&observed) && c.new.as_ref() != Some(&observed) {
                return Err("transaction target differs from old/new inventory".into());
            }
            if c.old.is_some() && c.old.as_ref() != Some(&observed) {
                return Err("missing rollback backup; manual recovery required".into());
            }
        } else if c.old.is_some() {
            return Err("missing original/backup; manual recovery required".into());
        }
    }
    for (i, c) in j.changes.iter().enumerate().rev() {
        let target = root.join(&c.target);
        let backup = dir.join(format!("old-{i}"));
        if backup.try_exists().map_err(err)? {
            if target.try_exists().map_err(err)? {
                remove_path(&target)?;
            }
            fs::rename(&backup, &target).map_err(err)?;
        } else if c.old.is_none() && target.try_exists().map_err(err)? {
            remove_path(&target)?;
        }
    }
    // Journal last: a failed rollback stays diagnosable and retryable.
    fs::remove_file(root.join(JOURNAL)).map_err(err)?;
    fs::remove_dir_all(dir).map_err(err)
}
fn recover(root: &Path) -> Result<bool> {
    let Some(bytes) = read_bytes(&root.join(JOURNAL), MAX_META)? else {
        return Ok(false);
    };
    let j: Journal = serde_json::from_slice(&bytes).map_err(err)?;
    let suffix = j
        .directory
        .strip_prefix(".resource-txn-")
        .ok_or("invalid transaction directory")?;
    uuid::Uuid::parse_str(suffix).map_err(err)?;
    if j.changes.len() > 3 {
        return Err("oversized transaction plan".into());
    }
    let mut seen = BTreeSet::new();
    for c in &j.changes {
        transaction_target(&c.target)?;
        if !seen.insert(&c.target) {
            return Err("duplicate transaction target".into());
        }
    }
    rollback(root, &j)?;
    Ok(true)
}
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(err)?;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(err)
}
/// Copy a resource snapshot into `target` and return the inventory of the copy.
///
/// The returned inventory can differ from `observed` on macOS: native artifacts
/// are re-signed after copying (see `resign_snapshot_native`), which rewrites
/// their bytes. Callers must record the **returned** inventory, not the source
/// one, or every later ownership check fails.
fn copy_snapshot(
    kind: Kind,
    source: &Path,
    target: &Path,
    observed: &Inventory,
) -> Result<Inventory> {
    fn copy_file(source: &Path, target: &Path, expected: u64) -> Result<()> {
        checked_path(source)?;
        let input = File::open(source).map_err(err)?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            // Only ordinary rwx permissions; never copy setuid/setgid/sticky.
            input.metadata().map_err(err)?.permissions().mode() & 0o777
        };
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .map_err(err)?;
        let copied = std::io::copy(&mut input.take(expected + 1), &mut output).map_err(err)?;
        if copied != expected {
            return Err("resource changed during bounded copy".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output
                .set_permissions(fs::Permissions::from_mode(mode))
                .map_err(err)?;
        }
        output.sync_all().map_err(err)
    }
    if source.is_file() {
        copy_file(
            source,
            target,
            observed
                .files
                .first()
                .ok_or("missing file inventory")?
                .bytes,
        )?;
    } else {
        fs::create_dir(target).map_err(err)?;
        for d in &observed.directories {
            fs::create_dir_all(target.join(d)).map_err(err)?;
        }
        for f in &observed.files {
            let to = target.join(&f.path);
            if let Some(p) = to.parent() {
                fs::create_dir_all(p).map_err(err)?;
            }
            copy_file(&source.join(&f.path), &to, f.bytes)?;
        }
    }
    if inventory(source)? != *observed {
        return Err("resource source changed during snapshot copy".into());
    }
    // Which copied files are loadable native artifacts is decided by the resource
    // KIND, because only the kind's validator reserves a place for one:
    //   - Extension: the single-file source is the artifact, even though its
    //     inventory path is `.` with no extension
    //   - Package: only direct children of `extensions/` (see `validate_source`),
    //     so a `.dylib` under `skills/`, `prompts/` or `themes/` is data
    //   - Skill: nothing. A skill only has to contain SKILL.md, so a same-suffix
    //     asset means nothing and must never be handed to `codesign`
    let native: std::collections::BTreeSet<PathBuf> = match kind {
        Kind::Extension => observed.files.iter().map(|f| f.path.clone()).collect(),
        Kind::Package => observed
            .files
            .iter()
            .map(|f| f.path.clone())
            .filter(|p| is_package_artifact(p))
            .collect(),
        Kind::Skill => std::collections::BTreeSet::new(),
    };
    let artifacts: Vec<PathBuf> = native.iter().map(|p| target.join(p)).collect();
    resign_snapshot_native(&artifacts)?;
    let copied = inventory(target)?;
    // Every byte outside the re-signed artifacts must still match the source.
    let comparable = |inv: &Inventory| Inventory {
        files: inv
            .files
            .iter()
            .filter(|f| !native.contains(&f.path))
            .cloned()
            .collect(),
        directories: inv.directories.clone(),
        sha256: String::new(),
    };
    if comparable(&copied) != comparable(observed) {
        return Err("resource snapshot copy does not match the source".into());
    }
    Ok(copied)
}

/// Whether a Package file is a native artifact: a direct child of `extensions/`
/// with the platform library extension. This mirrors what `validate_source`
/// accepts, so data files that merely use the same suffix elsewhere in the tree
/// are never handed to `codesign`.
fn is_package_artifact(path: &Path) -> bool {
    is_native_artifact(path) && path.components().count() == 2 && path.starts_with("extensions")
}

/// Whether a path uses this platform's native library extension.
fn is_native_artifact(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some(std::env::consts::DLL_EXTENSION)
}
/// macOS only: re-sign copied native artifacts so the kernel will map them.
///
/// A signed Mach-O carries a code directory whose hashes must match the bytes
/// the kernel maps. Copying is byte-exact, so a well-formed copy stays valid —
/// but a plain `io::copy` of a freshly linked cargo `cdylib` can also carry a
/// linker signature the kernel refuses. When it refuses, it does not return an
/// error: it kills the host that touched the page.
///
/// ```text
/// CODE SIGNING: process 20087[rpi]: rejecting invalid page at address 0x…
///   in file "~/.pidd/rpi-agent/extensions/librpi_superagent.dylib"
///   (cs_mtime:1794052202.55 != mtime:1794056571.77)
/// CODE SIGNING: cs_invalid_page(0x…): denying page sending SIGKILL
/// ```
///
/// No stderr reaches the caller and the only exit status is 137, so the symptom
/// reads as "rpi cannot start at all". `codesign -v` also reports these copies
/// as valid, so verifying first is not a substitute for signing.
///
/// Only native artifacts are re-signed; text resources are left untouched.
fn resign_snapshot_native(artifacts: &[PathBuf]) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    for path in artifacts {
        // Pin the ad-hoc identifier: `codesign --sign -` otherwise derives it from
        // the file NAME, so the same bytes staged under two different names sign
        // to different bytes. That would make an unchanged install look changed.
        let output = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", "com.rpi.native"])
            .arg(path)
            .output()
            .map_err(|e| format!("could not run codesign on {}: {e}", path.display()))?;
        if !output.status.success() {
            return Err(format!(
                "could not re-sign {} (the kernel will refuse to load it): {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    Ok(())
}

/// Small same-filesystem transaction; injection is unit-test-only, never an env backdoor.
fn publish(
    root: &Path,
    changes: Vec<(PathBuf, Option<PathBuf>)>,
    stage: tempfile::TempDir,
    mut before: impl FnMut(usize) -> Result<()>,
) -> Result<Vec<String>> {
    let directory = stage
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid staging directory")?
        .to_owned();
    let mut j = Journal {
        directory,
        changes: Vec::new(),
    };
    for (target, new) in &changes {
        transaction_target(target)?;
        let path = root.join(target);
        checked_path(&path)?;
        j.changes.push(Change {
            target: target.clone(),
            old: if path.try_exists().map_err(err)? {
                Some(inventory(&path)?)
            } else {
                None
            },
            new: new.as_ref().map(|p| inventory(p)).transpose()?,
        });
    }
    let journal_stage = stage.path().join("journal");
    write_new(&journal_stage, &json_bytes(&j)?)?;
    fs::rename(&journal_stage, root.join(JOURNAL)).map_err(err)?;
    // Do not auto-delete backup evidence if interrupted or rollback itself fails.
    let _owned = stage.keep();
    let result = (|| {
        for (i, (target, new)) in changes.iter().enumerate() {
            before(i * 2)?;
            let path = root.join(target);
            if j.changes[i].old.is_some() {
                fs::rename(&path, root.join(&j.directory).join(format!("old-{i}"))).map_err(err)?;
            }
            before(i * 2 + 1)?;
            if let Some(new) = new {
                fs::rename(new, &path).map_err(err)?;
            }
        }
        before(changes.len() * 2)?;
        Ok(())
    })();
    if let Err(error) = result {
        return match rollback(root, &j) {
            Ok(()) => Err(error),
            Err(r) => Err(format!(
                "{error}; rollback incomplete: {r}; run rpi package recover with this scope"
            )),
        };
    }
    // Commit point: removing the journal makes installed bytes authoritative.
    // Orphan staging after this point contains only old bytes, never active data.
    if let Err(error) = fs::remove_file(root.join(JOURNAL)) {
        return match rollback(root,&j) {
            Ok(())=>Err(format!("commit marker removal failed: {error}; rolled back")),
            Err(rollback)=>Err(format!("commit marker removal failed: {error}; rollback incomplete: {rollback}; run rpi package recover with this scope")),
        };
    }
    if let Err(e) = fs::remove_dir_all(root.join(&j.directory)) {
        return Ok(vec![format!(
            "committed; backup cleanup pending (OS error {:?}, {:?})",
            e.raw_os_error(),
            e.kind()
        )]);
    }
    Ok(Vec::new())
}
fn stage_dir(root: &Path) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(&format!(".resource-txn-{}", uuid::Uuid::new_v4().simple()))
        .rand_bytes(0)
        .tempdir_in(root)
        .map_err(err)
}

#[derive(Default)]
struct Options {
    op: String,
    kind: Option<Kind>,
    name: Option<String>,
    scope: Option<Scope>,
    source: Option<PathBuf>,
    version: Option<String>,
}
fn parse(kind: Option<Kind>, args: &[String]) -> Result<Options> {
    let op = args.first().ok_or("missing resource operation")?;
    let mut o = Options {
        op: match (kind, op.as_str()) {
            (Some(Kind::Package), "uninstall") => "remove".into(),
            _ => op.clone(),
        },
        kind,
        ..Default::default()
    };
    let mut pos = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if matches!(a.as_str(), "--scope" | "--path" | "--version") {
            i += 1;
            let v = args.get(i).ok_or("missing option value")?;
            if v.starts_with('-') {
                return Err("missing option value".into());
            }
            match a.as_str() {
                "--scope" => {
                    if o.scope.is_some() {
                        return Err("duplicate scope".into());
                    }
                    o.scope = Some(match v.as_str() {
                        "project" => Scope::Project,
                        "global" => Scope::Global,
                        _ => return Err("scope must be project or global".into()),
                    });
                }
                "--path" => {
                    if o.source.replace(v.into()).is_some() {
                        return Err("duplicate path".into());
                    }
                }
                _ => {
                    if v.trim().is_empty()
                        || v.len() > 128
                        || v.chars().any(char::is_control)
                        || o.version.replace(v.clone()).is_some()
                    {
                        return Err("invalid/duplicate version".into());
                    }
                }
            }
        } else if a.starts_with('-') {
            return Err(format!("unknown snapshot option {a}"));
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    let published_skill = kind == Some(Kind::Skill) && o.op == "install" && o.source.is_none();
    if o.scope.is_none() {
        if !published_skill {
            return Err("explicit --scope project|global is required".into());
        }
        o.scope = Some(Scope::Global);
    }
    if matches!(o.op.as_str(), "list" | "recover") {
        if !pos.is_empty() || o.source.is_some() || o.version.is_some() {
            return Err("unexpected list/recover arguments".into());
        }
        if o.op == "recover" {
            if kind.is_some_and(|kind| kind != Kind::Package) {
                return Err("use rpi package recover with this scope".into());
            }
            o.kind = None;
        }
    } else if matches!(
        o.op.as_str(),
        "inspect" | "install" | "update" | "reinstall" | "remove"
    ) {
        let (kind, name) = match (kind, pos.as_slice()) {
            (Some(kind), [name]) => (kind, name),
            (None, [kind, name]) => (Kind::parse(kind)?, name),
            (Some(_), _) => return Err("expected NAME".into()),
            (None, _) => return Err("expected KIND NAME".into()),
        };
        if o.op == "inspect" && kind == Kind::Package {
            legacy_package_identity(name)?;
        } else {
            identifier(name)?;
        }
        o.kind = Some(kind);
        o.name = pos.pop();
        let mutation = matches!(o.op.as_str(), "install" | "update" | "reinstall");
        if (mutation && o.source.is_none() && !published_skill)
            || (!mutation && (o.source.is_some() || o.version.is_some()))
        {
            return Err("install/update/reinstall require --path; inspect/remove reject it".into());
        }
    } else {
        return Err("unknown resource operation".into());
    }
    Ok(o)
}
fn validate_source(kind: Kind, source: &Path, inv: &Inventory) -> Result<()> {
    match kind {
        Kind::Skill => {
            if !source.is_dir() || !source.join("SKILL.md").is_file() {
                return Err("standalone Skill requires a directory containing SKILL.md".into());
            }
            let text =
                read_bytes(&source.join("SKILL.md"), 64 * 1024)?.ok_or("missing SKILL.md")?;
            std::str::from_utf8(&text).map_err(err)?;
        }
        Kind::Extension => {
            if !source.is_file()
                || source.extension().and_then(|s| s.to_str())
                    != Some(std::env::consts::DLL_EXTENSION)
            {
                return Err("extension source must be a platform native library file".into());
            }
        }
        Kind::Package => {
            if !source.is_dir() {
                return Err("package source must be a directory".into());
            }
            if !["extensions", "skills", "prompts", "themes"]
                .iter()
                .any(|s| source.join(s).is_dir())
                && inv.files.is_empty()
            {
                return Err("empty package".into());
            }
            for f in &inv.files {
                if f.path.starts_with("extensions")
                    && (f.path.components().count() != 2
                        || f.path.extension().and_then(|s| s.to_str())
                            != Some(std::env::consts::DLL_EXTENSION))
                {
                    return Err(
                        "Package extensions must be direct platform native artifacts".into(),
                    );
                }
            }
        }
    }
    Ok(())
}
fn explicit_source(path: &Path) -> Result<PathBuf> {
    let addressed = std::env::current_dir().map_err(err)?.join(path);
    let mut normalized = PathBuf::new();
    for component in addressed.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                checked_path(&normalized)?;
                if !normalized.pop() {
                    return Err("source escapes filesystem root".into());
                }
            }
            other => {
                normalized.push(other);
                // A Windows drive prefix (`C:` / `\\\\?\\C:`) becomes
                // absolute only after its RootDir component is appended.
                if !matches!(other, Component::Prefix(_)) && normalized.is_absolute() {
                    checked_path(&normalized)?;
                }
            }
        }
    }
    fs::canonicalize(normalized).map_err(err)
}
pub(crate) fn preflight_published_update(name: &str) -> Result<()> {
    let cwd = std::env::current_dir().map_err(err)?;
    let root = Scope::Global.root(&crate::config::AgentHome::process(), &cwd)?;
    let (_lease, _) = observation_lease(&root)?;
    let publication = publication_lease(&root, false, false)?;
    ensure_complete(&root)?;
    let inventory = receipts(&root)?;
    confirm_publication_observation(&root, &publication)?;
    let previous = inventory
        .resources
        .iter()
        .find(|receipt| receipt.kind == Kind::Package && receipt.name.eq_ignore_ascii_case(name));
    require_published_release(previous, name)?;
    Ok(())
}

fn require_published_release<'a>(previous: Option<&'a Receipt>, name: &str) -> Result<&'a Receipt> {
    let receipt = previous.ok_or("resource is not owned/installed; use install")?;
    if receipt.name != name {
        return Err("identity case collision".into());
    }
    if receipt.release.is_none() {
        return Err("package was installed from a local path; use rpi package update NAME --scope global --path PATH".into());
    }
    Ok(receipt)
}

fn mutate(root: &Path, o: &Options, release: Option<&str>) -> Result<Value> {
    let installing = o.op == "install";
    // Two installers can share the scope lease. Inspect the journal only
    // after acquiring publication ownership, when no writer can be mid-commit.
    let _lease = Lease::acquire(root, !installing, true)?.ok_or("missing resource lease")?;
    let _publication = if installing {
        publication_lease(root, true, true)?
    } else {
        None
    };
    ensure_complete(root)?;
    let _package_registry = if installing && o.kind == Some(Kind::Package) {
        Lease::acquire_named(root, "packages.lock", true, true)?
    } else {
        None
    };
    let mut r = receipts(root)?;
    let mut p = packages(root)?;
    let native: Vec<crate::install::InstalledNativePackage> =
        read_json(&root.join("native-packages.json"))?;
    let kind = o.kind.ok_or("missing kind")?;
    let name = o.name.as_deref().ok_or("missing name")?;
    let target = kind.target(name);
    let path = root.join(&target);
    checked_path(&path)?;
    let previous = r
        .resources
        .iter()
        .find(|r| r.kind == kind && r.name.eq_ignore_ascii_case(name))
        .cloned();
    for owned in r.resources.iter().filter(|r| r.kind == Kind::Package) {
        if p.packages.iter().find(|p| p.name == owned.name) != Some(&package_record(owned)) {
            return Err(
                "owned package receipt disagrees with native packages.json; refusing mutation"
                    .into(),
            );
        }
    }
    if kind == Kind::Extension {
        let removing_snapshot = o.op == "remove" && previous.is_some();
        if let Some(package) = native.iter().find(|package| {
            (!removing_snapshot && same_install_extension_name(&package.name, name))
                || legacy_extension_matches_path(package, &target)
                || package.artifact_names().any(|artifact| {
                    target
                        .file_name()
                        .is_some_and(|file| file.to_string_lossy().eq_ignore_ascii_case(&artifact))
                })
        }) {
            if removing_snapshot {
                return Err(format!(
                    "extension file is shared with native installation {}; refusing to remove it",
                    package.name,
                ));
            }
            return Err(format!(
                "extension identity/artifact owned by legacy native registry (even if missing): {}; use rpi uninstall {} to remove the native installation",
                package.name, package.name,
            ));
        }
    }
    if let Some(old) = &previous {
        if old.name != name {
            return Err("identity case collision".into());
        }
        if inventory(&path)? != old.inventory {
            return Err("owned resource content changed; refusing overwrite/removal".into());
        }
    }
    if o.op == "remove" && previous.is_none() {
        if path.try_exists().map_err(err)? {
            return Err("unmanaged destination: refusing removal".into());
        }
        return Ok(json!({"outcome":"absent","kind":kind,"name":name}));
    }
    if previous.is_none() && path.try_exists().map_err(err)? {
        return Err("unmanaged destination conflict".into());
    }
    if kind == Kind::Package
        && previous.is_none()
        && p.packages.iter().any(|p| p.name.eq_ignore_ascii_case(name))
    {
        return Err("package identity owned by native package link".into());
    }
    if matches!(o.op.as_str(), "update" | "reinstall") && previous.is_none() {
        return Err("resource is not owned/installed; use install".into());
    }
    let same_release_version = if kind == Kind::Package && o.op == "update" && release.is_some() {
        // The preflight releases its observation lease before network I/O.
        // Revalidate against the current receipt under the mutation lease.
        let old = require_published_release(previous.as_ref(), name)?;
        let installed = old
            .version
            .as_deref()
            .and_then(|version| semver::Version::parse(version).ok())
            .ok_or("invalid installed package version")?;
        let requested = o
            .version
            .as_deref()
            .and_then(|version| semver::Version::parse(version).ok())
            .ok_or("invalid requested package version")?;
        match requested.cmp_precedence(&installed) {
            std::cmp::Ordering::Less => {
                return Err(format!(
                    "cannot downgrade package from {installed} to {requested}"
                ));
            }
            std::cmp::Ordering::Equal => true,
            std::cmp::Ordering::Greater => false,
        }
    } else {
        false
    };
    let source = o
        .source
        .as_ref()
        .map(|path| explicit_source(path))
        .transpose()?;
    if let Some(source) = &source {
        let source_identity = path_identity(source)?;
        let root_identity = path_identity(root)?;
        if source_identity.starts_with(&root_identity)
            || root_identity.starts_with(&source_identity)
        {
            return Err("source/destination resource trees overlap".into());
        }
    }
    let stage = stage_dir(root)?;
    let mut next = None;
    if let Some(source) = source {
        // No Cargo metadata/build or native loader is called here.
        let inv = inventory(&source)?;
        validate_source(kind, &source, &inv)?;
        let version = o
            .version
            .clone()
            .or_else(|| previous.as_ref().and_then(|r| r.version.clone()));
        // Copy before building the receipt: on macOS the staged native artifacts
        // are re-signed, so the copy's inventory (which is what gets installed and
        // later re-verified against) differs from the source's.
        let staged = stage.path().join("snapshot");
        let copied = copy_snapshot(kind, &source, &staged, &inv)?;
        let receipt = Receipt {
            kind,
            name: name.into(),
            source,
            release: release.map(str::to_owned),
            version,
            target: target.clone(),
            inventory: copied,
        };
        if o.op == "install" || same_release_version {
            if let Some(old) = &previous {
                let same_source = match (&old.release, &receipt.release) {
                    (None, None) => old.source == receipt.source,
                    (old, received) => old == received,
                };
                if same_source
                    && old.version == receipt.version
                    && old.inventory == receipt.inventory
                {
                    return Ok(
                        json!({"outcome":"unchanged","resource":observe(root,o.scope.unwrap(),old,false)?}),
                    );
                }
                let error = if same_release_version {
                    "package version is already installed with different release provenance or content"
                } else if kind == Kind::Package && release.is_some() {
                    "already installed; use rpi package update NAME --scope global"
                } else {
                    "already installed; use update or reinstall with --path"
                };
                return Err(error.into());
            }
        }
        next = Some((receipt, staged));
    }
    r.resources.retain(|r| !(r.kind == kind && r.name == name));
    if kind == Kind::Package {
        p.packages.retain(|p| p.name != name);
        if let Some((new, _)) = &next {
            p.packages.push(package_record(new));
        }
    }
    if let Some((receipt, _)) = &next {
        r.resources.push(receipt.clone());
    }
    if r.resources.len() > 128 {
        return Err("resource receipts exceed 128 resources per scope".into());
    }
    r.resources.sort_by_key(|r| r.target.clone());
    p.packages.sort_by(|a, b| a.name.cmp(&b.name));
    let receipt_stage = stage.path().join("receipts");
    write_new(&receipt_stage, &json_bytes(&r)?)?;
    let mut changes = vec![
        (target, next.as_ref().map(|(_, p)| p.clone())),
        (PathBuf::from(RECEIPTS), Some(receipt_stage)),
    ];
    if kind == Kind::Package {
        let staged = stage.path().join("packages");
        write_new(&staged, &json_bytes(&p)?)?;
        changes.push((PathBuf::from("packages.json"), Some(staged)));
    }
    let mut data = json!({"outcome":if o.op=="remove"{"removed"}else if previous.is_some(){"replaced"}else{"installed"},"kind":kind,"name":name,"diagnostics":[],"resource":next.as_ref().map(|(r,_)|observe_inventory(root,o.scope.unwrap(),r,false,Ok(r.inventory.clone()))).transpose()?});
    // Bound the exact public envelope before publication. Reserve space for a
    // bounded post-commit backup-cleanup diagnostic (not a false operation error).
    if json_bytes(&success(o, data.clone()))
        .map_err(|error| format!("resource success result rejected before publication: {error}"))?
        .len()
        > MAX_META - 4096
    {
        return Err("resource success result exceeds bounded publication budget".into());
    }
    let parent = path.parent().ok_or("no resource parent")?;
    checked_path(parent)?;
    fs::create_dir_all(parent).map_err(err)?;
    let diagnostics = publish(root, changes, stage, |_| Ok(()))?;
    data["diagnostics"] = json!(diagnostics);
    Ok(data)
}
fn receipt_source(r: &Receipt) -> String {
    r.release
        .clone()
        .unwrap_or_else(|| r.source.to_string_lossy().into_owned())
}
fn package_record(r: &Receipt) -> crate::packages::ProjectPackage {
    crate::packages::ProjectPackage {
        name: r.name.clone(),
        version: r.version.clone().unwrap_or_default(),
        source: receipt_source(r),
        cargo_package: String::new(),
        artifacts: r
            .inventory
            .files
            .iter()
            .filter(|f| f.path.starts_with("extensions"))
            .filter_map(|f| {
                f.path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
            })
            .collect(),
    }
}
fn observe(root: &Path, scope: Scope, r: &Receipt, busy: bool) -> Result<Value> {
    observe_bounded(root, scope, r, busy, &mut InventoryBudget::default())
}
fn observe_bounded(
    root: &Path,
    scope: Scope,
    r: &Receipt,
    busy: bool,
    budget: &mut InventoryBudget,
) -> Result<Value> {
    let observed = inventory_bounded(&root.join(&r.target), budget);
    observe_inventory(root, scope, r, busy, observed)
}
fn observe_inventory(
    root: &Path,
    scope: Scope,
    r: &Receipt,
    busy: bool,
    observed: Result<Inventory>,
) -> Result<Value> {
    let mut diagnostics =
        vec!["native ABI compatibility is unverified; inspection never loads code".to_string()];
    let matches_receipt = observed.as_ref().ok() == Some(&r.inventory);
    if !matches_receipt {
        diagnostics.push("installed content is missing or differs from ownership receipt".into());
    }
    if let Err(e) = &observed {
        diagnostics.push(e.clone());
    }
    let selectable = if r.kind == Kind::Extension && !matches_receipt {
        json!({"extensions": []})
    } else {
        selectable(root, scope, r)
    };
    Ok(
        json!({"kind":r.kind,"scope":scope,"identity":format!("{}:{}:{}",if scope==Scope::Project{"project"}else{"global"},r.kind.dir(),r.name),"name":r.name,"source":receipt_source(r),"version":r.version,"ownership":"resource","installed":true,"inUse":busy,"loaded":null,"applied":null,"path":root.join(&r.target),"selectable":selectable,"recordedDigest":r.inventory.sha256,"observed":observed.ok(),"diagnostics":diagnostics}),
    )
}
fn selectable(root: &Path, scope: Scope, r: &Receipt) -> Value {
    match r.kind {
        Kind::Package => json!({"main_package":{"name":r.name,"scope":scope,"instructions":[]}}),
        Kind::Skill => json!({"skills":[root.join(&r.target)]}),
        Kind::Extension => json!({"extensions":[root.join(&r.target)]}),
    }
}
fn confirm_publication_observation(root: &Path, guard: &Option<Lease>) -> Result<()> {
    // If the persistent lock was created during traversal, retry under it.
    if guard.is_none()
        && root
            .join(crate::install::NATIVE_PACKAGES_LOCK_FILE)
            .try_exists()
            .map_err(err)?
    {
        return Err("resource publication initialized during observation; retry".into());
    }
    Ok(())
}

fn observe_native_extension(
    scope: Scope,
    package: &crate::install::InstalledNativePackage,
    path: Option<&Path>,
    busy: bool,
    budget: &mut InventoryBudget,
) -> Value {
    let observed = path
        .ok_or_else(|| {
            "legacy native installation has no recorded or discoverable library".to_string()
        })
        .and_then(|path| inventory_bounded(path, budget));
    let usable = observed.as_ref().is_ok_and(|inventory| {
        inventory.files.len() == 1 && inventory.files[0].path == Path::new(".")
    });
    let diagnostics = match &observed {
        Ok(_) if usable => {
            vec!["native ABI compatibility is unverified; inspection never loads code".to_string()]
        }
        Ok(_) => vec!["registered native extension path is not a library file".to_string()],
        Err(error) => vec![format!(
            "registered native extension file could not be observed: {error}"
        )],
    };
    let scope_name = if scope.is_project() {
        "project"
    } else {
        "global"
    };
    let selectable: Vec<_> = path.filter(|_| usable).into_iter().collect();
    json!({
        "kind": Kind::Extension, "scope": scope,
        "identity": format!("{scope_name}:extensions:{}", package.name),
        "name": package.name, "source": package.source,
        "version": (!package.version.trim().is_empty()).then_some(&package.version),
        "ownership": "legacy-native", "installed": true, "inUse": busy,
        "loaded": null, "applied": null, "path": path,
        "selectable": {"extensions": selectable}, "observed": observed.ok(),
        "diagnostics": diagnostics,
    })
}

fn matches_extension_request(requested: Option<&str>, package_name: &str, path: &Path) -> bool {
    requested.is_none_or(|name| {
        same_install_extension_name(name, package_name)
            || path.file_stem() == Some(std::ffi::OsStr::new(name))
    })
}

fn catalog(root: &Path, o: &Options) -> Result<Value> {
    checked_path(root)?;
    let (_observation_lease, busy) = observation_lease(root)?;
    let publication = publication_lease(root, false, false)?;
    let r = receipts(root)?;
    let p = if o.kind.is_none_or(|kind| kind == Kind::Package) {
        packages(root)?
    } else {
        Packages::default()
    };
    let native: Vec<crate::install::InstalledNativePackage> =
        if o.kind.is_none_or(|kind| kind == Kind::Extension) {
            read_json(&root.join("native-packages.json"))?
        } else {
            Vec::new()
        };
    let scope = o.scope.unwrap();
    let requested_name = (o.op == "inspect").then_some(o.name.as_deref()).flatten();
    let mut items = Vec::new();
    let mut owned = BTreeSet::new();
    let mut budget = InventoryBudget::default();
    for receipt in r
        .resources
        .iter()
        .filter(|r| o.kind.is_none_or(|kind| r.kind == kind))
    {
        owned.insert(receipt.target.clone());
        if requested_name.is_some_and(|name| {
            if receipt.kind == Kind::Extension {
                !same_install_extension_name(name, &receipt.name)
            } else {
                name != receipt.name
            }
        }) {
            continue;
        }
        items.push(observe_bounded(root, scope, receipt, busy, &mut budget)?);
    }
    let extension_dir = root.join(Kind::Extension.dir());
    let mut registered = BTreeSet::new();
    for package in &native {
        for artifact in &package.artifacts {
            let path = crate::install::checked_registered_artifact_path(&extension_dir, artifact)?;
            registered.insert(crate::install::native_artifact_identity(artifact));
            if matches_extension_request(requested_name, &package.name, &path) {
                if items.len() >= MAX_FILES {
                    return Err("catalog exceeds entry limit".into());
                }
                items.push(observe_native_extension(
                    scope,
                    package,
                    Some(&path),
                    busy,
                    &mut budget,
                ));
            }
        }
    }
    let mut legacy_resolved = BTreeSet::new();
    for kind in [Kind::Package, Kind::Skill, Kind::Extension]
        .into_iter()
        .filter(|&kind| o.kind.is_none_or(|selected| kind == selected))
    {
        let directory = root.join(kind.dir());
        checked_path(&directory)?;
        let entries = match fs::read_dir(directory) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(err(e)),
        };
        for entry in entries {
            let entry = entry.map_err(err)?;
            let file_name = entry.file_name();
            let target = Path::new(kind.dir()).join(&file_name);
            if kind == Kind::Extension
                && registered.contains(&crate::install::native_artifact_identity(
                    &file_name.to_string_lossy(),
                ))
            {
                continue;
            }
            if let Some(package) = native.iter().find(|package| {
                kind == Kind::Extension && legacy_extension_matches_path(package, &target)
            }) {
                legacy_resolved.insert(package.name.as_str());
                if matches_extension_request(requested_name, &package.name, &target) {
                    if items.len() >= MAX_FILES {
                        return Err("catalog exceeds entry limit".into());
                    }
                    items.push(observe_native_extension(
                        scope,
                        package,
                        Some(&entry.path()),
                        busy,
                        &mut budget,
                    ));
                }
                continue;
            }
            if owned.contains(&target) {
                continue;
            }
            let name = if kind == Kind::Extension {
                target.file_stem().unwrap_or_default()
            } else {
                &file_name
            };
            if requested_name.is_some_and(|requested| name != std::ffi::OsStr::new(requested)) {
                continue;
            }
            if items.len() >= MAX_FILES {
                return Err("catalog exceeds entry limit".into());
            }
            let name = if kind == Kind::Extension {
                name.to_str().unwrap_or("")
            } else {
                name.to_str().ok_or("non UTF8 candidate")?
            };
            let pkg = p
                .packages
                .iter()
                .find(|p| kind == Kind::Package && p.name == name);
            let inv = inventory_bounded(&entry.path(), &mut budget);
            let diagnostics = match &inv {
                Ok(_) => vec!["unverified candidate; no code executed".to_string()],
                Err(e) => vec![e.clone()],
            };
            items.push(json!({"kind":kind,"scope":scope,"identity":format!("{}:{}:{}",if scope==Scope::Project{"project"}else{"global"},kind.dir(),name),"name":name,"source":pkg.map(|p|p.source.clone()),"version":pkg.filter(|p|!p.version.is_empty()).map(|p|&p.version),"ownership":if pkg.is_some(){"legacy-native"}else{"unmanaged"},"installed":pkg.is_some(),"inUse":busy,"loaded":null,"applied":null,"path":entry.path(),"observed":inv.ok(),"diagnostics":diagnostics}));
        }
    }
    for package in native.iter().filter(|package| {
        package.artifacts.is_empty()
            && !legacy_resolved.contains(package.name.as_str())
            && requested_name.is_none_or(|name| same_install_extension_name(name, &package.name))
    }) {
        if items.len() >= MAX_FILES {
            return Err("catalog exceeds entry limit".into());
        }
        items.push(observe_native_extension(
            scope,
            package,
            None,
            busy,
            &mut budget,
        ));
    }
    confirm_publication_observation(root, &publication)?;
    if o.op == "inspect" && items.is_empty() {
        return Err("resource not found".into());
    }
    items.sort_by_key(|i| i["identity"].as_str().unwrap_or("").to_string());
    // When no persistent lock existed initially, first publication could have
    // started during traversal. Its lock inode is never unlinked: reject and
    // retry rather than returning any potentially mixed observation.
    if _observation_lease.is_none() && root.join(LEASE).try_exists().map_err(err)? {
        return Err("resource ownership initialized during observation; retry catalog".into());
    }
    let mut diagnostics = Vec::new();
    if root.join(JOURNAL).try_exists().map_err(err)? {
        diagnostics.push("incomplete transaction; run rpi package recover with this scope".into());
    }
    for receipt in r
        .resources
        .iter()
        .filter(|receipt| receipt.kind == Kind::Extension)
    {
        if o.kind.is_none_or(|kind| kind == Kind::Extension)
            && requested_name.is_none_or(|name| same_install_extension_name(name, &receipt.name))
            && native
                .iter()
                .any(|package| same_install_extension_name(&package.name, &receipt.name))
        {
            diagnostics.push(format!(
                "extension {} has both a managed snapshot and a native installation; inspect both records before removing one",
                receipt.name,
            ));
        }
    }
    Ok(json!({"outcome":"observed", "resources":items, "diagnostics":diagnostics}))
}
fn success(o: &Options, data: Value) -> Value {
    json!({"version":1,"success":true,"operation":o.op,"scope":o.scope,"kind":o.kind,"name":o.name,"data":data})
}
pub(crate) fn print_snapshot_help(kind: Kind) {
    println!(
        "Local {kind} snapshots (JSON v1):\n  rpi import {kind} NAME --path PATH --scope project|global [--version TEXT]\n  rpi {kind} list --scope project|global\n  rpi {kind} inspect|remove NAME --scope project|global\n  rpi {kind} update|reinstall NAME --path PATH --scope project|global [--version TEXT]",
        kind = kind.command()
    );
    match kind {
        Kind::Package => println!("  rpi package uninstall NAME --scope project|global  Alias for remove"),
        Kind::Skill => println!(
            "\nInstall from pi-rust/rpi-skills (global by default):\n  rpi install NAME --kind skill [--version VERSION] [--scope project|global]\n  rpi skill install NAME [options]    Alias: rpi skills install NAME [options]"
        ),
        Kind::Extension => {}
    }
}

fn wants_help(args: &[String]) -> bool {
    args.is_empty() || args.iter().any(|a| matches!(a.as_str(), "--help" | "-h"))
}

pub(crate) async fn run_skill(args: &[String]) -> i32 {
    let args = crate::args::without_offline_flag(args);
    if wants_help(&args) {
        return run(Kind::Skill, &args);
    }
    let mut options = match parse(Some(Kind::Skill), &args) {
        Ok(options) => options,
        Err(error) => return report_failure(None, &error),
    };
    let result = async {
        if options.op != "install" || options.source.is_some() {
            return execute(&options, None);
        }
        let name = options.name.as_deref().ok_or("missing Skill name")?;
        let release = crate::agent_package::stage_skill(name, options.version.as_deref()).await?;
        options.source = Some(release.root);
        options.version = Some(release.version);
        execute(&options, Some(&release.origin))
    }
    .await;
    report_result(&options, result)
}

pub(crate) fn run(kind: Kind, args: &[String]) -> i32 {
    if wants_help(args) {
        println!("Usage: rpi {} <command>\n", kind.command());
        print_snapshot_help(kind);
        return 0;
    }
    run_with_release(Some(kind), args, None)
}

pub(crate) fn run_import(args: &[String]) -> i32 {
    if wants_help(args) {
        println!("Usage: rpi import <skill|skills|extension|package> NAME --path PATH --scope project|global [--version TEXT]\n\nCopy and register a local Skill directory, compiled extension library, or unpacked Agent package.");
        return 0;
    }
    let mut snapshot_args = vec!["install".into()];
    snapshot_args.extend(crate::args::without_offline_flag(args));
    run_with_release(None, &snapshot_args, None)
}

pub(crate) fn run_legacy(args: &[String]) -> i32 {
    if wants_help(args) {
        println!("rpi resource list|inspect|install|update|reinstall|remove|recover --scope project|global\nMutations: KIND NAME --path PATH [--version TEXT]; remove/inspect: KIND NAME.\nLocal snapshots only; no builds or native registration. JSON v1, 256 KiB bound.");
        return 0;
    }
    run_with_release(None, args, None)
}

pub(crate) fn publish_release(args: &[String], url: &str) -> i32 {
    run_with_release(Some(Kind::Package), args, Some(url))
}

fn run_with_release(kind: Option<Kind>, args: &[String], release: Option<&str>) -> i32 {
    match parse(kind, args) {
        Ok(options) => report_result(&options, execute(&options, release)),
        Err(error) => report_failure(None, &error),
    }
}

fn execute(o: &Options, release: Option<&str>) -> Result<Value> {
    let cwd = std::env::current_dir().map_err(err)?;
    let root = o
        .scope
        .unwrap()
        .root(&crate::config::AgentHome::process(), &cwd)?;
    let data = if matches!(o.op.as_str(), "list" | "inspect") {
        catalog(&root, o)?
    } else if o.op == "recover" {
        let _lease = Lease::acquire(&root, true, true)?;
        json!({"outcome":if recover(&root)?{"recovered"}else{"unchanged"}})
    } else {
        mutate(&root, o, release)?
    };
    Ok(success(o, data))
}

fn report_result(options: &Options, result: Result<Value>) -> i32 {
    match result.and_then(|v| json_bytes(&v)) {
        Ok(bytes) => {
            println!("{}", String::from_utf8_lossy(&bytes));
            0
        }
        Err(error) => report_failure(Some(options), &error),
    }
}

pub(crate) fn report_published_update_error(name: &str, error: &str) -> i32 {
    let context = Options {
        op: "update".into(),
        kind: Some(Kind::Package),
        scope: Some(Scope::Global),
        name: Some(name.into()),
        ..Default::default()
    };
    report_failure(Some(&context), error)
}

fn report_failure(context: Option<&Options>, error: &str) -> i32 {
    let bounded = error.chars().take(2048).collect::<String>();
    println!(
        "{}",
        json!({"version":1,"success":false,"operation":context.map(|o|&o.op),"scope":context.and_then(|o|o.scope),"kind":context.and_then(|o|o.kind),"name":context.and_then(|o|o.name.as_ref()),"error":bounded})
    );
    1
}

#[cfg(test)]
mod regressions;
#[cfg(test)]
mod tests;
