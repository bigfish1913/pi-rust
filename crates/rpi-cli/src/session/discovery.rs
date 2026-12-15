//! Read-only discovery, selection, and picker summaries for saved sessions.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rpi_harness::session::jsonl::JsonlSessionMetadata;
use rpi_harness::session::memory::SystemClock;
use rpi_harness::session::session::DefaultIdGenerator;

use super::{
    BuildError, SessionSelection, session_root_of, session_store_backend, session_store_is_db,
    session_store_path,
};
use crate::startup_diagnostics::{Phase, StartupSpan};

/// Which sessions a picker lists. The default is [`Self::Project`]: with a
/// shared `sessionDir`, a flat list over every cwd directory buries the current
/// project's history (fork issue DavidHinton-xcpc/pi-rust#13). `All` is an
/// explicit opt-in and rows carry their project so the list stays traceable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionScope {
    #[default]
    Project,
    All,
}

impl SessionScope {
    pub fn toggled(self) -> Self {
        match self {
            Self::Project => Self::All,
            Self::All => Self::Project,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "this project",
            Self::All => "all projects",
        }
    }
}

/// Resolve the metadata a restore selection names, without opening the file.
///
/// Used by [`super::peek_restored_session_cwd`] and [`super::restore_session`]. No session
/// lock is claimed and nothing is created.
pub(super) async fn resolve_restore_target(
    selection: &SessionSelection,
    cwd: &str,
) -> Result<Option<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    match selection {
        SessionSelection::Latest { dir } => {
            let metas = list_session_metadata_in_dir(cwd, dir).await?;
            Ok(first_resumable_session(&metas).cloned())
        }
        SessionSelection::ById { id, dir } => find_session_metadata(id, cwd, dir).await,
        SessionSelection::ByExactId { id, dir } => {
            let metas =
                list_session_metadata_with_id_check(cwd, dir, SessionScope::All, Some(id)).await?;
            unique_session_match(metas.iter().filter(|meta| meta.id == *id), id)
        }
        SessionSelection::Fork { .. }
        | SessionSelection::New { .. }
        | SessionSelection::Ephemeral => Ok(None),
    }
}

/// Resolve a path in the configured session directory or a saved-session selector.
pub(super) async fn find_session_metadata(
    selector: &str,
    cwd: &str,
    dir: &Path,
) -> Result<Option<JsonlSessionMetadata>, BuildError> {
    if is_session_path(selector) {
        let path = Path::new(cwd).join(selector);
        let is_under_root = if session_store_is_db() {
            // 库模式的路径是虚拟键：直接按调用方给的会话根（dir）做前缀判定
            // ——不要过 store_root_for（它按"文件在桶里"的路径形状推根，而
            // 这里 dir 本身就是根）。
            let root_text = rpi_tools::fs_key(&dir.to_string_lossy());
            let path_text = path.to_string_lossy().replace(char::from(92), "/");
            path_text.starts_with(&format!("{}/", root_text.trim_end_matches('/')))
        } else {
            let root = std::fs::canonicalize(Path::new(cwd).join(dir)).ok();
            root.is_some_and(|root| {
                // Normal sessions live one project directory down. The TUI All
                // picker also lists older files stored directly in the root.
                path.ancestors().skip(1).take(2).any(|ancestor| {
                    std::fs::canonicalize(ancestor).is_ok_and(|parent| parent == root)
                })
            })
        };
        return Ok(path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| {
                if is_under_root && name.ends_with(".jsonl") && !name.ends_with(".progress.jsonl") {
                    session_metadata_at(&path)
                } else {
                    None
                }
            }));
    }
    if selector.is_empty() {
        return Ok(None);
    }
    let metas =
        list_session_metadata_with_id_check(cwd, dir, SessionScope::All, Some(selector)).await?;
    if let Some(exact_id) =
        unique_session_match(metas.iter().filter(|m| m.id == selector), selector)?
    {
        return Ok(Some(exact_id));
    }

    let exact_name = unique_session_match(
        metas.iter().filter(|m| {
            let path = Path::new(&m.path);
            path.file_name().and_then(|name| name.to_str()) == Some(selector)
                || path.file_stem().and_then(|stem| stem.to_str()) == Some(selector)
        }),
        selector,
    )?;
    if exact_name.is_some() || selector.ends_with(".jsonl") {
        return Ok(exact_name);
    }

    unique_session_match(
        metas.iter().filter(|m| {
            m.id.starts_with(selector)
                || Path::new(&m.path)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(selector))
        }),
        selector,
    )
}

fn is_session_path(selector: &str) -> bool {
    selector.contains(std::path::is_separator)
        || matches!(
            Path::new(selector).components().next(),
            Some(
                std::path::Component::Prefix(_)
                    | std::path::Component::CurDir
                    | std::path::Component::ParentDir
            )
        )
}

fn unique_session_match<'a>(
    mut matches: impl Iterator<Item = &'a JsonlSessionMetadata>,
    selector: &str,
) -> Result<Option<JsonlSessionMetadata>, BuildError> {
    let first = matches.next();
    if matches.next().is_some() {
        return Err(BuildError::SessionOpen(format!(
            "multiple saved sessions match {selector:?}. Use an exact session file path."
        )));
    }
    Ok(first.cloned())
}

pub(super) async fn resolve_fork_source(
    source: &str,
    cwd: &str,
    dir: &Path,
) -> Result<JsonlSessionMetadata, BuildError> {
    // A fork can read an explicit session file outside the saved-session root.
    let file = session_metadata_at(&Path::new(cwd).join(source));
    let matched = if file.is_some() || is_session_path(source) {
        file
    } else {
        find_session_metadata(source, cwd, dir).await?
    };
    matched.ok_or_else(|| BuildError::SessionNotFound {
        requested: format!("--fork {source}"),
        dir: dir.display().to_string(),
    })
}

/// The metadata of the JSONL session file at `path`, or `None` when `path` is
/// not a readable session file.
pub(crate) fn session_metadata_at(path: &Path) -> Option<JsonlSessionMetadata> {
    use rpi_harness::session::jsonl::codec::{metadata_from_header, parse_header};
    use std::io::BufRead;

    if session_store_is_db() {
        let raw = path.to_string_lossy().into_owned();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        let modified_at = store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs
                    .file_meta_sync(&key)
                    .ok()
                    .flatten()
                    .map(|(_, mtime)| mtime),
                StoreSync::Turso(fs) => fs
                    .file_meta_sync(&key)
                    .ok()
                    .flatten()
                    .map(|(_, mtime)| mtime),
            },
            &root,
        )?;
        let head = store_sync_prefix(&root, &key, 8 * 1024)?;
        let head = String::from_utf8_lossy(&head);
        let header = parse_header(head.lines().next().unwrap_or("").trim_end()).ok()?;
        return Some(metadata_from_header(&header, &raw, modified_at));
    }

    let path = std::fs::canonicalize(path).ok()?;
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified_at = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64);
    let mut first_line = String::new();
    std::io::BufReader::new(std::fs::File::open(&path).ok()?)
        .read_line(&mut first_line)
        .ok()?;
    let header = parse_header(first_line.trim_end()).ok()?;
    Some(metadata_from_header(
        &header,
        &path.to_string_lossy(),
        modified_at,
    ))
}

pub(crate) async fn list_session_metadata_in_dir(
    cwd: &str,
    dir: &Path,
) -> Result<Vec<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    list_session_metadata_in_scope_in_dir(cwd, dir, SessionScope::All).await
}

/// Scope-aware metadata listing for pickers. `Project` passes the cwd to the
/// repo's typed list API, so the enumeration and the open path agree on which
/// directory belongs to this project.
pub(crate) async fn list_session_metadata_in_scope_in_dir(
    cwd: &str,
    dir: &Path,
    scope: SessionScope,
) -> Result<Vec<JsonlSessionMetadata>, BuildError> {
    list_session_metadata_with_id_check(cwd, dir, scope, None).await
}

async fn list_session_metadata_with_id_check(
    cwd: &str,
    dir: &Path,
    scope: SessionScope,
    requested_id: Option<&str>,
) -> Result<Vec<rpi_harness::session::jsonl::JsonlSessionMetadata>, BuildError> {
    use rpi_harness::session::jsonl::{
        JsonlSessionListOptions, JsonlSessionRepo, JsonlSessionRepoOptions,
    };
    use rpi_tools::FileSystem;

    let fs: Arc<dyn FileSystem> = super::session_fs(dir, Path::new(cwd))?;
    let repo = JsonlSessionRepo::with_env_cwd(JsonlSessionRepoOptions {
        fs: fs.clone(),
        sessions_root: dir.to_string_lossy().into_owned(),
        clock: Arc::new(SystemClock),
        ids: Arc::new(DefaultIdGenerator::new()),
    });
    let options = JsonlSessionListOptions {
        cwd: match scope {
            SessionScope::Project => Some(cwd.to_string()),
            SessionScope::All => None,
        },
    };
    let metadata_lookup = StartupSpan::start(Phase::MetadataLookup);
    let result = match requested_id {
        Some(id) => repo.list_typed_for_id(&options, id).await,
        None => repo.list_typed(&options).await,
    }
    .map_err(|e| BuildError::SessionDir(format!("list sessions: {e}")));
    if result.is_ok() {
        metadata_lookup.finish();
    }
    result
}

/// A cheap, display-oriented summary of one JSONL session file.
///
/// The session pickers (`-r` and `/session`) need enough context to tell saved
/// sessions apart. The header-only [`JsonlSessionMetadata`] carries no name and
/// no transcript, so a list built from it renders as a wall of identical
/// `2026-09-25T15-05-15-847Z_…` file names — including the many header-only
/// sessions an abandoned launch leaves behind. This reads just the head (and a
/// small tail, for a late `--name`/`/name` fact) of the file to recover:
///
/// - the session display name, when one was recorded;
/// - the first user prompt, single-lined and truncated, for a readable label;
/// - whether the file is header-only (nothing to resume).
///
/// It intentionally does **not** parse the whole log: sessions can be tens of
/// megabytes, and the picker runs over every session at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummary {
    /// The session display name (`--name` / `/name`), if one was recorded.
    pub name: Option<String>,
    /// The first user prompt, single-lined and trimmed to a label-sized length.
    pub preview: Option<String>,
    /// True when the file holds only its header (a session with no content).
    pub empty: bool,
    /// On-disk size in bytes (a rough content-volume hint for the picker).
    pub bytes: u64,
}

/// Bytes read from the head of a session file to recover a name + first prompt.
const SUMMARY_HEAD_BYTES: u64 = 256 * 1024;
/// Bytes read from the tail of a session file to recover a late name fact.
const SUMMARY_TAIL_BYTES: u64 = 8 * 1024;
/// Longest preview retained (characters, not bytes).
const SUMMARY_PREVIEW_CHARS: usize = 80;

/// Summarize one session file for the pickers. Best-effort: an unreadable or
/// malformed file yields a summary with `empty: false` and no label, so it is
/// still selectable rather than silently dropped.
pub fn summarize_session_file(path: &Path) -> SessionSummary {
    use std::io::{Read, Seek, SeekFrom};

    if session_store_is_db() {
        return summarize_session_in_store(path);
    }

    let Ok(mut file) = std::fs::File::open(path) else {
        return SessionSummary::default();
    };
    let Ok(size) = file.metadata().map(|m| m.len()) else {
        return SessionSummary::default();
    };
    if size == 0 {
        return SessionSummary {
            name: None,
            preview: None,
            empty: true,
            bytes: 0,
        };
    }

    // Head: the header line (for the empty check) + a name fact + the first user
    // prompt. The whole window is scanned; it is already in memory.
    let mut head = vec![0u8; SUMMARY_HEAD_BYTES.min(size) as usize];
    let head_len = file.read(&mut head).unwrap_or(0);
    head.truncate(head_len);
    let head = String::from_utf8_lossy(&head);
    let mut lines: Vec<&str> = head.lines().collect();
    let header_len = lines.first().map(|line| line.len()).unwrap_or(0);
    // A header-only file is exactly the header plus an optional trailing `\n`.
    let empty = (size as usize) <= header_len + 1;
    // When the window stopped short of the file end, its final line is partial:
    // drop it so a half-read message can never be mistaken for a complete one.
    if (head_len as u64) < size && !lines.is_empty() {
        lines.pop();
    }

    let mut summary = SessionSummary {
        name: None,
        preview: None,
        empty,
        bytes: size,
    };
    for line in lines {
        apply_summary_line(line, &mut summary);
    }

    // Tail: a name set late in the session lives after the head window. Read the
    // last window and scan only complete lines so a torn/partial first line is
    // ignored. Only do this when the file is larger than the head window.
    if size > SUMMARY_HEAD_BYTES
        && file
            .seek(SeekFrom::End(-(SUMMARY_TAIL_BYTES as i64)))
            .is_ok()
    {
        let mut tail = Vec::new();
        if file.read_to_end(&mut tail).is_ok() {
            let tail = String::from_utf8_lossy(&tail);
            let mut tail_lines = tail.lines();
            // Drop the possibly-partial first line of the window.
            tail_lines.next();
            for line in tail_lines {
                if let Some(name) = name_from_line(line) {
                    summary.name = name;
                }
            }
        }
    }
    summary
}

/// 扩展 .so、settings.json 等仍是真实文件。
fn is_session_store_path(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy().ends_with(".jsonl"))
        .unwrap_or(false)
}

/// 导入源读取：库里有就读库，没有读盘（CLI 的 --import 源通常是外部文件）。
pub(crate) fn read_session_source(path: &Path) -> std::io::Result<Vec<u8>> {
    if session_store_is_db() && is_session_store_path(path) {
        match read_session_bytes(path) {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    std::fs::read(path)
}

/// 按当前存储模式读会话文件全文（库模式读库）。测试与 CLI 的"外部文件读"
/// 用这个，避免对虚拟路径做 std::fs。
pub fn read_session_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    if session_store_is_db() && is_session_store_path(path) {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        return match store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs.read_bytes_sync(&key).ok(),
                StoreSync::Turso(fs) => fs.read_bytes_sync(&key).ok(),
            },
            &root,
        ) {
            Some(Some(bytes)) => Ok(bytes),
            Some(None) => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            None => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };
    }
    std::fs::read(path)
}

/// 按当前存储模式写会话文件全文（库模式写库）。
pub fn write_session_bytes(path: &Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    let bytes = bytes.as_ref();
    if session_store_is_db() && is_session_store_path(path) {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        // 逻辑目录补齐（根与父目录之间的层级），否则 list_dir 看不到这条键。
        let root_text = root.to_string_lossy().replace(char::from(92), "/");
        let mut cursor = path.parent().map(Path::to_path_buf);
        let mut dirs = Vec::new();
        let root_prefix = root_text.trim_end_matches('/');
        while let Some(dir) = cursor {
            let dir_text = dir.to_string_lossy().replace(char::from(92), "/");
            if !dir_text.starts_with(root_prefix) {
                break;
            }
            dirs.push(dir_text);
            cursor = dir.parent().map(Path::to_path_buf);
        }
        dirs.reverse();
        return store_sync(
            |store| match store {
                StoreSync::Redb(fs) => {
                    for dir in &dirs {
                        if fs.create_dir_sync(dir).is_err() {
                            return None;
                        }
                    }
                    match fs.write_bytes_sync(&key, bytes) {
                        Ok(()) => Some(()),
                        Err(_) => None,
                    }
                }
                StoreSync::Turso(fs) => {
                    for dir in &dirs {
                        fs.create_dir_sync(dir).ok()?;
                    }
                    fs.write_bytes_sync(&key, bytes).ok()
                }
            },
            &root,
        )
        .map(|_| ())
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    std::fs::write(path, bytes)
}

/// 会话文件/逻辑目录是否存在（按模式）。
pub fn session_file_exists(path: &Path) -> bool {
    if session_store_is_db() {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        return store_sync(
            |store| match store {
                StoreSync::Redb(fs) => Some(
                    fs.file_meta_sync(&key).ok().flatten().is_some()
                        || fs.is_dir_sync(&key).ok().unwrap_or(false),
                ),
                StoreSync::Turso(fs) => Some(
                    fs.file_meta_sync(&key).ok().flatten().is_some()
                        || fs.is_dir_sync(&key).ok().unwrap_or(false),
                ),
            },
            &root,
        )
        .unwrap_or(false);
    }
    path.exists()
}

/// 该会话是否被写者租约占用（库模式查租约表；文件模式看 .lock）。
pub fn session_locked(path: &Path) -> bool {
    if session_store_is_db() {
        let raw = path.to_string_lossy();
        let root = store_root_for(&raw);
        let key = rpi_tools::fs_key(&raw);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        return store_sync(
            |store| match store {
                StoreSync::Redb(fs) => fs.lease_held_sync(&key, now).ok(),
                StoreSync::Turso(fs) => fs.lease_held_sync(&key, now).ok(),
            },
            &root,
        )
        .unwrap_or(false);
    }
    false
}

/// 会话路径 → 库根：向上找包含 `.store.redb|.store.sqlite` 的目录（路径可能
/// 少了桶层），找不到按祖辈两级兜底。
fn store_root_for(path_text: &str) -> PathBuf {
    let key = rpi_tools::fs_key(path_text);
    let normalized = Path::new(&key);
    if !is_session_store_path(normalized) {
        // 目录参数（列举时的桶目录）：根 = 父目录。
        if let Some(parent) = normalized.parent() {
            return parent.to_path_buf();
        }
    }
    // 文件：最近的名叫 `sessions` 的祖先就是根（引擎/宿主的会话根恒叫这个名字）。
    if let Some(root) = normalized.ancestors().skip(1).take(4).find(|ancestor| {
        ancestor
            .file_name()
            .map(|n| n == "sessions")
            .unwrap_or(false)
    }) {
        return root.to_path_buf();
    }
    // 没有 `sessions` 祖先（测试里的临时根）：取祖辈两级（`<root>/<bucket>/<f>`
    // 的形状）；根下的遗留文件会多上一层，但读写两侧同规则即一致。
    if let Some(grand) = normalized.ancestors().nth(2) {
        // 目录参数（列举时的桶目录）：根 = 父目录。
        return grand.to_path_buf();
    }
    if let Some(parent) = normalized.parent() {
        return parent.to_path_buf();
    }
    // 会话路径的形状是 `<root>/<bucket>/<file>.jsonl`：根 = 祖辈两级。对根下的
    // 遗留文件（没有桶层）会多上一层——查找侧同用这条规则，两边一致即可。
    // （不靠"祖先里有库文件"判断：宿主/测试会在上层目录留下无关的库。）
    session_root_of(&rpi_tools::fs_key(path_text))
}

/// 库模式下的摘要（文件在库里）：同一窗口尺寸，前缀/尾窗从库读。
fn summarize_session_in_store(path: &Path) -> SessionSummary {
    let raw = path.to_string_lossy();
    let root = store_root_for(&raw);
    let key = rpi_tools::fs_key(&raw);
    let Some(size) = store_sync_meta(&root, &key) else {
        return SessionSummary::default();
    };
    if size == 0 {
        return SessionSummary::default();
    }
    let head_len = SUMMARY_HEAD_BYTES.min(size) as usize;
    let Some(head) = store_sync_prefix(&root, &key, head_len) else {
        return SessionSummary::default();
    };
    let header_len = head
        .split(|byte| *byte == b'\n')
        .next()
        .map_or(0, <[u8]>::len);
    let empty = (size as usize) <= header_len + 1;
    let text = String::from_utf8_lossy(&head);
    let mut lines: Vec<&str> = text.lines().collect();
    if (head.len() as u64) < size && !lines.is_empty() {
        lines.pop();
    }
    let mut summary = SessionSummary {
        name: None,
        preview: None,
        empty,
        bytes: size,
    };
    for line in lines {
        apply_summary_line(line, &mut summary);
    }
    if size > SUMMARY_HEAD_BYTES {
        let offset = size - SUMMARY_TAIL_BYTES.min(size);
        if let Some(tail) =
            store_sync_range(&root, &key, offset, SUMMARY_TAIL_BYTES.min(size) as usize)
        {
            let tail = String::from_utf8_lossy(&tail);
            let mut tail_lines = tail.lines();
            tail_lines.next();
            for line in tail_lines {
                if let Some(name) = name_from_line(line) {
                    summary.name = name;
                }
            }
        }
    }
    summary
}

fn store_sync_meta(root: &Path, key: &str) -> Option<u64> {
    store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.file_meta_sync(key).ok().flatten().map(|(len, _)| len),
            StoreSync::Turso(fs) => fs.file_meta_sync(key).ok().flatten().map(|(len, _)| len),
        },
        root,
    )
}

fn store_sync_prefix(root: &Path, key: &str, len: usize) -> Option<Vec<u8>> {
    store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.read_bytes_prefix_sync(key, len).ok().flatten(),
            StoreSync::Turso(fs) => fs.read_bytes_prefix_sync(key, len).ok().flatten(),
        },
        root,
    )
}

fn store_sync_range(root: &Path, key: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    store_sync(
        |store| match store {
            StoreSync::Redb(fs) => fs.read_bytes_range_sync(key, offset, len).ok().flatten(),
            StoreSync::Turso(fs) => fs.read_bytes_range_sync(key, offset, len).ok().flatten(),
        },
        root,
    )
}

enum StoreSync {
    Redb(Arc<rpi_tools::redb_fs::RedbFs>),
    Turso(Arc<rpi_tools::libsql_fs::TursoFs>),
}

fn store_sync<R>(run: impl FnOnce(&StoreSync) -> Option<R>, root: &Path) -> Option<R> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<StoreSync>>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache.lock().ok()?;
    // 缓存键/库路径统一用归一键：调用方传进来的根可能带反斜杠或正斜杠，
    // 混用会把同一个库开两次（redb 单写者）。
    let root_key = PathBuf::from(rpi_tools::fs_key(&root.to_string_lossy()));
    let store = if let Some(store) = guard.get(&root_key) {
        Arc::clone(store)
    } else {
        let db = session_store_path(&root_key);
        let opened = if session_store_backend() == "redb" {
            rpi_tools::redb_fs::RedbFs::open(&db, root)
                .map(|fs| StoreSync::Redb(Arc::new(fs)))
                .map_err(|e| e.to_string())
        } else {
            // sqlite 与 hot 的读面都在冷库（hot 的同步摘要不做缓存回填）。
            rpi_tools::libsql_fs::TursoFs::open(&db, root)
                .map(|fs| StoreSync::Turso(Arc::new(fs)))
                .map_err(|e| e.to_string())
        };
        let store = Arc::new(opened.ok()?);
        guard.insert(root_key, Arc::clone(&store));
        store
    };
    drop(guard);
    run(&store)
}

/// Extract the name from a `{"kind":"fact","fact":"name","name":…}` line.
/// Returns `Some(None)` for an explicit `name: null` (the fact was cleared).
fn name_from_line(line: &str) -> Option<Option<String>> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("kind").and_then(|v| v.as_str()) != Some("fact") {
        return None;
    }
    if value.get("fact").and_then(|v| v.as_str()) != Some("name") {
        return None;
    }
    Some(match value.get("name") {
        Some(serde_json::Value::String(name)) => Some(name.clone()),
        _ => None,
    })
}

/// Fold one JSONL line into `summary`: record a name fact, or capture the first
/// user prompt as the preview.
fn apply_summary_line(line: &str, summary: &mut SessionSummary) {
    if let Some(name) = name_from_line(line) {
        summary.name = name;
        return;
    }
    if summary.preview.is_some() {
        return;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    if value.get("kind").and_then(|v| v.as_str()) != Some("entry") {
        return;
    }
    if value.get("type").and_then(|v| v.as_str()) != Some("message") {
        return;
    }
    let Some(message) = value.get("message") else {
        return;
    };
    if message.get("role").and_then(|v| v.as_str()) != Some("user") {
        return;
    }
    let text = match message.get("content") {
        Some(serde_json::Value::String(text)) => Some(text.as_str()),
        Some(serde_json::Value::Array(blocks)) => blocks.iter().find_map(|block| {
            (block.get("type").and_then(|v| v.as_str()) == Some("text"))
                .then(|| block.get("text").and_then(|v| v.as_str()))
                .flatten()
        }),
        _ => None,
    };
    let Some(text) = text else { return };
    let collapsed = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return;
    }
    summary.preview = Some(collapsed.chars().take(SUMMARY_PREVIEW_CHARS).collect());
}

/// The human label for a session row: its recorded name, else the first user
/// prompt, else a marker that says the file has no transcript to show. Shared
/// by the startup picker and the in-TUI `/session` selector.
pub fn session_display_label(summary: &SessionSummary) -> String {
    if let Some(name) = summary.name.as_deref().map(str::trim) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    match summary.preview.as_deref().map(str::trim) {
        Some(preview) if !preview.is_empty() => preview.to_string(),
        _ => "(no messages)".to_string(),
    }
}

/// Compact byte count (1.2MB / 34KB / 512B), shared by the startup picker and
/// the in-TUI `/session` selector.
pub fn format_session_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{bytes}B")
    }
}

/// The first 8 characters of a session id, enough to disambiguate two rows that
/// share a timestamp without shouting the whole UUID.
pub fn short_session_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}

/// One listed session file. `project` is the cwd-encoded directory name when
/// the row comes from a project subdirectory; `None` for legacy files that sit
/// directly under the sessions root. The All view renders it so a flat list is
/// still attributable to a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileEntry {
    pub path: PathBuf,
    pub project: Option<String>,
}

/// Synchronously list every JSONL session file under `dir`, newest-first by
/// modification time. Kept for callers that explicitly want the full set (e.g.
/// resolving a session by id); pickers use [`list_session_files_in_scope_sync`].
///
/// The repo's [`super::list_session_metadata`] is async and scans one cwd-encoded
/// subdirectory level; the in-TUI `/session` selector runs on the blocking key
/// thread and cannot await it, so this walks the same layout directly. Both
/// `.jsonl` files directly under `dir` and one level of subdirectories are
/// accepted.
pub fn list_session_files_sync(dir: &Path) -> Vec<PathBuf> {
    list_entries_sync(dir, None)
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

/// Scope-aware synchronous listing for the `/session` selector.
///
/// `Project` resolves the current project's directory with the *same* encoding
/// the repo uses for create/open (`jsonl_session_directory_name`), rather than
/// re-deriving it: the old flat walk and the open path disagreed about which
/// files belong to this project (fork issue #13). `All` keeps the old layout but
/// tags each row with its project directory.
pub fn list_session_files_in_scope_sync(
    cwd: &Path,
    dir: &Path,
    scope: SessionScope,
) -> Vec<SessionFileEntry> {
    let project_dir = match scope {
        SessionScope::Project => {
            let resolved = normalize_cwd(cwd);
            Some(rpi_harness::session::jsonl::jsonl_session_directory_name(
                &resolved.to_string_lossy(),
            ))
        }
        SessionScope::All => None,
    };
    match project_dir {
        Some(name) => list_entries_sync(&dir.join(&name), None),
        None => list_entries_sync(dir, Some(true)),
    }
}

/// Mirror the repo's `absolute_path` normalization for a cwd path: the picker
/// runs on the blocking key thread and cannot await the `FileSystem` trait, so
/// this is the synchronous equivalent of `OsExecutionEnv::absolute_path`.
fn normalize_cwd(cwd: &Path) -> PathBuf {
    let absolute = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(cwd)
    };
    // Lexical normalization only (`.` / `..` components), no symlink or FS
    // access — the repo's normalize_absolute is likewise purely lexical.
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn list_entries_sync(dir: &Path, tag_projects: Option<bool>) -> Vec<SessionFileEntry> {
    let tag_projects = tag_projects.unwrap_or(false);
    let mut files: Vec<(SessionFileEntry, std::time::SystemTime)> = Vec::new();
    let mut visit = |path: PathBuf, project: Option<String>| {
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl")
            || path.to_string_lossy().ends_with(".progress.jsonl")
        {
            return;
        }
        let modified = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        files.push((SessionFileEntry { path, project }, modified));
    };
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let project = if tag_projects {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                } else {
                    None
                };
                if let Ok(inner) = std::fs::read_dir(&path) {
                    for child in inner.flatten() {
                        visit(child.path(), project.clone());
                    }
                }
            } else {
                visit(path, None);
            }
        }
    }
    files.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    files.into_iter().map(|(entry, _)| entry).collect()
}

/// Pick the session `--continue`/`-c` should open: the newest session that has
/// content (a header-only session resumes to an empty transcript). Falls back to
/// the newest overall when every session is empty, and `None` only when the
/// list is empty.
fn first_resumable_session(
    metas: &[rpi_harness::session::jsonl::JsonlSessionMetadata],
) -> Option<&rpi_harness::session::jsonl::JsonlSessionMetadata> {
    metas
        .iter()
        .find(|meta| !summarize_session_file(Path::new(&meta.path)).empty)
        .or_else(|| metas.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique scratch file for one summary test.
    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rpi-summary-{}-{nanos}-{name}.jsonl",
            std::process::id()
        ));
        path
    }

    #[test]
    fn summary_marks_a_header_only_session_empty() {
        let path = scratch("empty");
        std::fs::write(
            &path,
            "{\"kind\":\"header\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"x\"}\n",
        )
        .unwrap();
        let summary = summarize_session_file(&path);
        assert!(summary.empty, "a header-only file has nothing to resume");
        assert!(summary.preview.is_none());
        assert_eq!(summary.bytes, std::fs::metadata(&path).unwrap().len());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn summary_reads_the_first_user_prompt_and_name() {
        let path = scratch("content");
        let body = concat!(
            "{\"kind\":\"header\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"x\"}\n",
            "{\"kind\":\"fact\",\"seq\":1,\"fact\":\"name\",\"name\":\"fix resume picker\"}\n",
            "{\"kind\":\"record\",\"type\":\"operation_started\",\"id\":\"r1\"}\n",
            "{\"kind\":\"entry\",\"lane\":\"main\",\"type\":\"message\",\"id\":\"e1\",\"message\":{\"kind\":\"user\",\"role\":\"user\",\"content\":\"read the rpi -r picker\"}}\n",
            "{\"kind\":\"entry\",\"lane\":\"main\",\"type\":\"message\",\"id\":\"e2\",\"message\":{\"kind\":\"assistant\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"second\"}]}}\n",
        );
        std::fs::write(&path, body).unwrap();
        let summary = summarize_session_file(&path);
        assert!(!summary.empty);
        assert_eq!(summary.name.as_deref(), Some("fix resume picker"));
        assert_eq!(summary.preview.as_deref(), Some("read the rpi -r picker"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn summary_extracts_a_block_style_user_prompt() {
        let path = scratch("blocks");
        let body = concat!(
            "{\"kind\":\"header\",\"version\":4,\"id\":\"abc\",\"createdAt\":1,\"cwd\":\"x\"}\n",
            "{\"kind\":\"entry\",\"type\":\"message\",\"id\":\"e1\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"line one\\nline two\"}]}}\n",
        );
        std::fs::write(&path, body).unwrap();
        let summary = summarize_session_file(&path);
        assert_eq!(summary.preview.as_deref(), Some("line one line two"));
        assert_eq!(session_display_label(&summary), "line one line two");
        std::fs::remove_file(&path).ok();
    }

    fn meta_for(path: &Path, id: &str) -> rpi_harness::session::jsonl::JsonlSessionMetadata {
        rpi_harness::session::jsonl::JsonlSessionMetadata {
            id: id.to_string(),
            created_at: 0,
            cwd: ".".to_string(),
            path: path.to_string_lossy().into_owned(),
            modified_at: 0,
            source_format: rpi_harness::session::jsonl::JsonlSourceFormat::V4,
            parent_session_id: None,
            legacy_parent_session_path: None,
            metadata: None,
        }
    }

    #[test]
    fn continue_skips_newer_empty_sessions() {
        let empty = scratch("newest-empty");
        std::fs::write(
            &empty,
            "{\"kind\":\"header\",\"version\":4,\"id\":\"empty\",\"createdAt\":1,\"cwd\":\"x\"}\n",
        )
        .unwrap();
        let content = scratch("older-content");
        std::fs::write(
            &content,
            concat!(
                "{\"kind\":\"header\",\"version\":4,\"id\":\"old\",\"createdAt\":1,\"cwd\":\"x\"}\n",
                "{\"kind\":\"entry\",\"type\":\"message\",\"id\":\"e1\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            ),
        )
        .unwrap();

        let metas = vec![meta_for(&empty, "empty"), meta_for(&content, "old")];
        let picked = first_resumable_session(&metas).expect("a resumable session");
        assert_eq!(picked.id, "old");

        // When every session is empty, fall back to the newest rather than
        // erroring.
        let all_empty = vec![meta_for(&empty, "empty")];
        assert_eq!(first_resumable_session(&all_empty).unwrap().id, "empty");

        std::fs::remove_file(&empty).ok();
        std::fs::remove_file(&content).ok();
    }

    #[test]
    fn list_session_files_sync_walks_the_cwd_subdirectory() {
        let root = std::env::temp_dir().join(format!("rpi-summary-{}-dir", std::process::id()));
        let nested = root.join("--proj--");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("2026-01-01_a.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let sidecar = nested.join("2026-01-01_a.jsonl.progress.jsonl");
        std::fs::write(&sidecar, "{}\n").unwrap();
        let found = list_session_files_sync(&root);
        assert!(found.iter().any(|p| p == &file));
        assert!(!found.contains(&sidecar));
        std::fs::remove_dir_all(&root).ok();
    }

    /// Regression for fork issue #13: with a shared session root, the default
    /// picker scope must show only this project's sessions, and All must show
    /// every project with its directory tag so a flat list stays traceable.
    #[test]
    fn review_issue13_default_scope_is_this_project_and_all_is_tagged() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("project");
        let own = root.join(rpi_harness::session::jsonl::jsonl_session_directory_name(
            &cwd.to_string_lossy(),
        ));
        let foreign = root.join("--some-other-project--");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        let own_file = own.join("2026-01-01_own.jsonl");
        let foreign_file = foreign.join("2026-01-02_foreign.jsonl");
        std::fs::write(&own_file, "{}\n").unwrap();
        std::fs::write(&foreign_file, "{}\n").unwrap();
        // A legacy file directly under the root is not a project subdirectory.
        let legacy = root.join("2026-01-03_legacy.jsonl");
        std::fs::write(&legacy, "{}\n").unwrap();

        let project = list_session_files_in_scope_sync(&cwd, &root, SessionScope::Project);
        assert_eq!(project.len(), 1, "default scope must not flatten projects");
        assert_eq!(project[0].path, own_file);
        assert_eq!(project[0].project, None);

        let all = list_session_files_in_scope_sync(&cwd, &root, SessionScope::All);
        assert_eq!(all.len(), 3);
        let own_project = own.file_name().unwrap().to_str().unwrap();
        assert!(
            all.iter()
                .any(|e| e.path == own_file && e.project.as_deref() == Some(own_project))
        );
        assert!(
            all.iter().any(|e| e.path == foreign_file
                && e.project.as_deref() == Some("--some-other-project--"))
        );
        assert!(all.iter().any(|e| e.path == legacy && e.project.is_none()));

        assert_eq!(SessionScope::Project.toggled(), SessionScope::All);
        assert_eq!(SessionScope::All.toggled(), SessionScope::Project);
        assert_eq!(SessionScope::default(), SessionScope::Project);
    }

    /// The project directory name must be the repo's own encoding, not a
    /// re-derivation that drifts from create/open. A relative cwd resolves
    /// against the process cwd the same way `OsExecutionEnv::absolute_path` does.
    #[test]
    fn review_issue13_project_scope_uses_the_repo_directory_encoding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("project");
        let name =
            rpi_harness::session::jsonl::jsonl_session_directory_name(&cwd.to_string_lossy());
        std::fs::create_dir_all(root.join(&name)).unwrap();
        let file = root.join(&name).join("a.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        // A look-alike directory that a naive "last path component" derivation
        // would pick instead. The repo encodes the *full* cwd, so this must not
        // be listed by the Project scope.
        let lookalike = root.join("--project--");
        std::fs::create_dir_all(&lookalike).unwrap();
        let other_file = lookalike.join("b.jsonl");
        std::fs::write(&other_file, "{}\n").unwrap();
        let found = list_session_files_in_scope_sync(&cwd, &root, SessionScope::Project);
        assert_eq!(
            found,
            vec![SessionFileEntry {
                path: file,
                project: None
            }]
        );
    }
}
