//! redb-backed [`FileSystem`] for database-only session storage.
//!
//! Why this exists (2026-12-06): the harness persists sessions through
//! `JsonlSessionStorage`, whose only storage seam is `Arc<dyn FileSystem>`.
//! Every session read/write already goes through that trait (the JSONL repo has
//! no direct `std::fs` calls), so replacing the environment with a DB-backed
//! one moves the session journal into an embedded database **without touching
//! any replay / reducer / lease logic**.
//!
//! Layout: one redb database holds
//!   `files:  path -> (bytes, mtime_ms)`
//!   `dirs:   path -> ()`
//!   `leases: path -> (owner, expires_ms)`
//! Paths are the same absolute strings the session layer passes (it works on
//! absolute paths); nothing ever touches the real filesystem.
//!
//! Semantics notes:
//! - `append_file` = read-modify-write in one redb write transaction, so it is
//!   atomic and visible as a whole.
//! - `sync_file`/`sync_directory` are `Ok(())`: a redb `commit()` is already the
//!   durability boundary, which is stronger than an fsync-ahead-of-data no-op.
//! - `try_acquire_writer_lease` is a real cross-process fence: the lease row
//!   carries an owner token + expiry, held for `LEASE_TTL_MS`; `verify_fence`
//!   re-checks the row so a stolen/expired lease fails closed instead of
//!   silently writing.
//! - Directories are logical (`dirs` table); no real directories are created.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use redb::{Database, ReadableTable, TableDefinition};

use crate::env::{AppendFile, FileContent, FileInfo, FileKind, FileSystem, ReadFile, WriterLease};
use crate::error::{FileError, FileErrorCode};
use crate::normalize;

const FILES: TableDefinition<'static, &'static str, (&'static [u8], i64)> =
    TableDefinition::new("files");
const DIRS: TableDefinition<'static, &'static str, ()> = TableDefinition::new("dirs");
const LEASES: TableDefinition<'static, &'static str, (&'static str, i64)> =
    TableDefinition::new("leases");
/// JSONL 行表：`(path, ord) -> (seq|u64::MAX, kind, entry_type, parent_id, bytes)`。
/// `seq = u64::MAX` / 空串表示 None（redb 值类型不引入 Option 依赖）。
const ENTRIES: TableDefinition<
    'static,
    (&'static str, u64),
    (
        u64,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static [u8],
    ),
> = TableDefinition::new("entries_v2");
/// 段化标记（行表为准；BLOB 文件不在表里）。
const SEGMENTED: TableDefinition<'static, &'static str, ()> = TableDefinition::new("segmented");
/// 每行字节偏移（范围读直接定位重叠行，不复制全段正文）。
const ENTRY_OFFSETS: TableDefinition<'static, (&'static str, u64), u64> =
    TableDefinition::new("entry_offsets");
/// offsets 表是否已为该键建立（写整文件时失效，下次打开重建）。
const ENTRY_OFFSETS_VALID: TableDefinition<'static, &'static str, ()> =
    TableDefinition::new("entry_offsets_valid");
/// 逻辑文件大小（元数据不读行/不读 blob）。
const SIZES: TableDefinition<'static, &'static str, u64> = TableDefinition::new("sizes");
/// schema/迁移标记（`entries_backfilled` 等）。
const META: TableDefinition<'static, &'static str, &'static str> = TableDefinition::new("meta");

/// v1 行表（`(seq, kind, entry_type, parent_id, bytes)`，无 id/lane/leaf）。
/// **redb 按值类型校验表，改 tuple 必须换表名**；旧表在 open 时迁移后删除。
const ENTRIES_V1: TableDefinition<
    'static,
    (&'static str, u64),
    (u64, &'static str, &'static str, &'static str, &'static [u8]),
> = TableDefinition::new("entries");

/// 过渡版行表：名字 entries、已带 id/lane/leaf（本日晚期短窗口写出的库）。
const ENTRIES_V8: TableDefinition<
    'static,
    (&'static str, u64),
    (
        u64,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static [u8],
    ),
> = TableDefinition::new("entries");

/// Lease lifetime. Long enough for one turn, short enough to self-heal after a
/// crash; `verify_fence` re-checks ownership before every mutation.
pub const LEASE_TTL_MS: i64 = 10 * 60 * 1000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn err(code: FileErrorCode, path: &str, message: impl Into<String>) -> FileError {
    FileError::new(code, message).with_path(path)
}

/// Normalize to the canonical key form: forward slashes, no trailing slash,
/// no `.` / `..` segments. Purely lexical (there are no symlinks to resolve).

fn file_name_of(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// 测试探针：范围读实际物化的正文字节数（验证只取重叠行）。
pub(crate) static RANGE_BODY_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// A redb-backed [`FileSystem`]. Cheap to clone (the database handle is shared).
#[derive(Clone)]

pub struct RedbFs {
    db: Arc<Database>,
    cwd: PathBuf,
    counter: Arc<AtomicU64>,
    /// 单调 mtime：毫秒时间戳在同毫秒内多次写会相等，排序/新鲜度比较需要严格递增。
    last_mtime: Arc<AtomicI64>,
}

/// 进程内共享的 Database（redb 独占锁：同进程二次 open 必须复用）。
static SHARED_DBS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<Database>>>,
> = std::sync::OnceLock::new();

impl RedbFs {
    fn cache_key(db_path: &Path) -> PathBuf {
        let parent = db_path
            .parent()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
            .unwrap_or_default();
        let name = db_path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        parent.join(name)
    }

    /// 库文件被改名后清掉旧路径缓存：否则再次 open 旧路径会拿到已改名库的
    /// 句柄，写入落到错误文件（迁移 `.store.redb` → cache 后实测）。
    pub fn forget_cached(db_path: impl AsRef<Path>) {
        let key = Self::cache_key(db_path.as_ref());
        if let Some(shared) = SHARED_DBS.get() {
            if let Ok(mut guard) = shared.lock() {
                guard.remove(&key);
            }
        }
    }

    /// 关闭进程内全部库句柄（测试模拟重启）。
    pub fn clear_cache() {
        if let Some(shared) = SHARED_DBS.get() {
            if let Ok(mut guard) = shared.lock() {
                guard.clear();
            }
        }
    }

    /// 进程内共享的 Database（同进程第二次 open 同一文件会因 redb 独占锁失败，
    /// 宿主与引擎都必须拿到同一个实例）。
    pub fn open(db_path: impl AsRef<Path>, cwd: impl Into<PathBuf>) -> Result<Self, FileError> {
        let db_path = db_path.as_ref();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &db_path.to_string_lossy(),
                    format!("redb fs: create db dir failed: {e}"),
                )
            })?;
        }
        // 键 = 规范化父目录 + 文件名（宿主与引擎传的根字符串斜杠可能不同）
        let key = Self::cache_key(db_path);
        let shared =
            SHARED_DBS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let mut guard = shared.lock().map_err(|_| {
            err(
                FileErrorCode::Unknown,
                &db_path.to_string_lossy(),
                "redb fs: shared map poisoned",
            )
        })?;
        let db = if let Some(db) = guard.get(&key) {
            Arc::clone(db)
        } else {
            let mut db = Database::create(db_path).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &db_path.to_string_lossy(),
                    format!("redb fs: open db failed: {e}"),
                )
            })?;
            // One-shot compaction of oversized stores (old full stores reused as
            // the hot cache keep dead pages after the cold import; a plain
            // rewrite shrinks the 40MB+ files). Marker: once per file.
            let oversized = std::fs::metadata(db_path)
                .map(|meta| meta.len() > 24 * 1024 * 1024)
                .unwrap_or(false);
            if oversized {
                let compacted = db
                    .begin_read()
                    .ok()
                    .and_then(|txn| {
                        txn.open_table(META)
                            .ok()
                            .and_then(|table| table.get("compacted").ok().flatten())
                    })
                    .is_some();
                if !compacted {
                    if let Err(e) = db.compact() {
                        eprintln!("[redb] compact failed: {e:?}");
                    } else if let Ok(txn) = db.begin_write() {
                        if let Ok(mut table) = txn.open_table(META) {
                            let _ = table.insert("compacted", "1");
                        }
                        let _ = txn.commit();
                    }
                }
            }
            let db = Arc::new(db);
            guard.insert(key, Arc::clone(&db));
            db
        };
        drop(guard);
        let has_v2 = db
            .begin_read()
            .ok()
            .and_then(|txn| txn.open_table(ENTRIES).ok())
            .is_some();
        if !has_v2 {
            // 行表换名（redb 按值类型校验表）。失败留给下次 open 重试。
            if let Err(e) = Self::migrate_entries_table(&db) {
                eprintln!("[redb] entries migration failed: {e:?}");
            }
        }
        let needs_backfill = db
            .begin_read()
            .ok()
            .and_then(|txn| {
                txn.open_table(META)
                    .ok()
                    .and_then(|table| table.get("entries_backfilled").ok().flatten())
            })
            .is_none();
        if needs_backfill {
            // 回填是纯优化：并发 open 可能撞上写事务（redb 单写者），失败就
            // 留到下次 open 重试，不能因此让整个库打不开。
            let _ = Self::backfill_entry_metadata(&db);
        }
        Ok(Self {
            db,
            cwd: cwd.into(),
            counter: Arc::new(AtomicU64::new(0)),
            last_mtime: Arc::new(AtomicI64::new(0)),
        })
    }

    /// 把旧 `entries` 表迁到 `entries_v2`（v1 六字段或过渡八字段都可），
    /// 然后删除旧表。单条解析失败的行仍迁移（元数据留空，读方回退）。
    fn migrate_entries_table(db: &Database) -> Result<(), FileError> {
        enum Old {
            V1,
            V8,
        }
        /// 迁移中统一的行形态。
        struct Row {
            ord: u64,
            seq: u64,
            path: String,
            kind: String,
            entry_type: String,
            parent_id: String,
            id: String,
            lane: String,
            leaf_id: String,
            bytes: Vec<u8>,
        }
        let (old, rows) = {
            let txn = db.begin_read().map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    "entries_v2",
                    format!("redb fs: read: {e}"),
                )
            })?;
            if let Ok(table) = txn.open_table(ENTRIES_V1) {
                let mut rows = Vec::new();
                for row in table.iter().map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        "entries_v2",
                        format!("redb fs: iter: {e}"),
                    )
                })? {
                    let (k, v) = row.map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            "entries_v2",
                            format!("redb fs: row: {e}"),
                        )
                    })?;
                    let (path, ord) = k.value();
                    let (seq, kind, entry_type, parent_id, bytes) = v.value();
                    let parsed = crate::jsonl_segment::split_segment_lines(bytes, path)
                        .ok()
                        .and_then(|lines| lines.first().cloned());
                    rows.push(Row {
                        ord,
                        seq,
                        path: path.to_string(),
                        kind: kind.to_string(),
                        entry_type: entry_type.to_string(),
                        parent_id: parent_id.to_string(),
                        id: parsed
                            .as_ref()
                            .and_then(|l| l.id.clone())
                            .unwrap_or_default(),
                        lane: parsed
                            .as_ref()
                            .and_then(|l| l.lane.clone())
                            .unwrap_or_default(),
                        leaf_id: parsed
                            .as_ref()
                            .and_then(|l| l.leaf_id.clone())
                            .unwrap_or_default(),
                        bytes: bytes.to_vec(),
                    });
                }
                (Old::V1, rows)
            } else if let Ok(table) = txn.open_table(ENTRIES_V8) {
                let mut rows = Vec::new();
                for row in table.iter().map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        "entries_v2",
                        format!("redb fs: iter: {e}"),
                    )
                })? {
                    let (k, v) = row.map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            "entries_v2",
                            format!("redb fs: row: {e}"),
                        )
                    })?;
                    let (path, ord) = k.value();
                    let (seq, kind, entry_type, parent_id, id, lane, leaf_id, bytes) = v.value();
                    rows.push(Row {
                        ord,
                        seq,
                        path: path.to_string(),
                        kind: kind.to_string(),
                        entry_type: entry_type.to_string(),
                        parent_id: parent_id.to_string(),
                        id: id.to_string(),
                        lane: lane.to_string(),
                        leaf_id: leaf_id.to_string(),
                        bytes: bytes.to_vec(),
                    });
                }
                (Old::V8, rows)
            } else {
                return Ok(());
            }
        };
        let txn = db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                "entries_v2",
                format!("redb fs: write: {e}"),
            )
        })?;
        {
            let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    "entries_v2",
                    format!("redb fs: entries: {e}"),
                )
            })?;
            for row in rows {
                entries
                    .insert(
                        &(row.path.as_str(), row.ord),
                        (
                            row.seq,
                            row.kind.as_str(),
                            row.entry_type.as_str(),
                            row.parent_id.as_str(),
                            row.id.as_str(),
                            row.lane.as_str(),
                            row.leaf_id.as_str(),
                            row.bytes.as_slice(),
                        ),
                    )
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &row.path,
                            format!("redb fs: entry: {e}"),
                        )
                    })?;
            }
        }
        match old {
            Old::V1 => {
                txn.delete_table(ENTRIES_V1).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        "entries_v2",
                        format!("redb fs: delete: {e}"),
                    )
                })?;
            }
            Old::V8 => {
                txn.delete_table(ENTRIES_V8).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        "entries_v2",
                        format!("redb fs: delete: {e}"),
                    )
                })?;
            }
        }
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                "entries_v2",
                format!("redb fs: commit: {e}"),
            )
        })
    }

    /// 一次性回填：上一版写入的 entry 行没有 id/lane/leaf_id 元数据。
    /// 逐行从 payload 重抽后重写，成功后写 schema 标记；单条解析失败跳过
    /// （fast count 会因缺 id 退回全回放）。
    fn backfill_entry_metadata(db: &Database) -> Result<(), FileError> {
        let key = "entries_backfilled";
        struct Pending {
            ord: u64,
            seq: u64,
            path: String,
            kind: String,
            entry_type: String,
            parent_id: String,
            id: String,
            lane: String,
            leaf_id: String,
            bytes: Vec<u8>,
        }
        let pending: Vec<Pending> = {
            let txn = db
                .begin_read()
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: read: {e}")))?;
            let Ok(entries) = txn.open_table(ENTRIES) else {
                return Ok(());
            };
            let mut out = Vec::new();
            for row in entries
                .iter()
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: iter: {e}")))?
            {
                let (k, v) = row
                    .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: row: {e}")))?;
                let (path, ord) = k.value();
                let (seq, kind, entry_type, parent_id, id, _lane, _leaf_id, bytes) = v.value();
                if !id.is_empty() {
                    continue;
                }
                let Ok(parsed) = crate::jsonl_segment::split_segment_lines(bytes, path) else {
                    continue;
                };
                let Some(line) = parsed.first() else {
                    continue;
                };
                if line.id.is_none() && line.lane.is_none() && line.leaf_id.is_none() {
                    continue;
                }
                out.push(Pending {
                    ord,
                    seq,
                    path: path.to_string(),
                    kind: kind.to_string(),
                    entry_type: entry_type.to_string(),
                    parent_id: parent_id.to_string(),
                    id: line.id.clone().unwrap_or_default(),
                    lane: line.lane.clone().unwrap_or_default(),
                    leaf_id: line.leaf_id.clone().unwrap_or_default(),
                    bytes: bytes.to_vec(),
                });
            }
            out
        };
        if !pending.is_empty() {
            let txn = db
                .begin_write()
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: write: {e}")))?;
            {
                let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
                for row in pending {
                    entries
                        .insert(
                            &(row.path.as_str(), row.ord),
                            (
                                row.seq,
                                row.kind.as_str(),
                                row.entry_type.as_str(),
                                row.parent_id.as_str(),
                                row.id.as_str(),
                                row.lane.as_str(),
                                row.leaf_id.as_str(),
                                row.bytes.as_slice(),
                            ),
                        )
                        .map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &row.path,
                                format!("redb fs: entry: {e}"),
                            )
                        })?;
                }
            }
            txn.commit()
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: commit: {e}")))?;
        }
        let txn = db
            .begin_write()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: write: {e}")))?;
        {
            let mut meta = txn
                .open_table(META)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: meta: {e}")))?;
            meta.insert(key, "1")
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: meta: {e}")))?;
        }
        txn.commit()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: commit: {e}")))
    }

    /// 强制重跑 entry 元数据回填（测试用）。
    #[doc(hidden)]
    pub fn debug_backfill(&self) -> Result<(), FileError> {
        Self::backfill_entry_metadata(&self.db)
    }

    /// Sync read for host index code that cannot await (returns None when absent).
    pub fn read_bytes_sync(&self, key: &str) -> Result<Option<Vec<u8>>, FileError> {
        Ok(self.read_file(key)?.map(|(bytes, _)| bytes))
    }

    /// Sync prefix read（宿主会话索引：只取首行 header）。
    ///
    /// redb 没有部分读，这里整值读出后截断；Err 面与
    /// [`Self::read_bytes_sync`] 一致。
    pub fn read_bytes_prefix_sync(
        &self,
        key: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>, FileError> {
        if !self.is_segmented(key)? {
            return Ok(self.read_file(key)?.map(|(mut bytes, _)| {
                bytes.truncate(max.min(bytes.len()));
                bytes
            }));
        }
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let table = match txn.open_table(FILES) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => {
                return Err(err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: table: {e}"),
                ));
            }
        };
        if table
            .get(key)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: get: {e}")))?
            .is_none()
        {
            return Ok(None);
        }
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for row in entries
            .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?
        {
            if out.len() >= max {
                break;
            }
            let (k, value) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            if k.value().0 != key {
                break;
            }
            let bytes = value.value().7;
            let take = (max - out.len()).min(bytes.len());
            out.extend_from_slice(&bytes[..take]);
        }
        Ok(Some(out))
    }

    /// 一次读取取（名称, 主分支 message 数）。与 libSQL 版同语义；redb
    /// 没有 SQL，用骨架在 Rust 里回溯，只对 fact 行按需取 payload。
    pub async fn session_facts_async(
        &self,
        key: &str,
    ) -> Result<(Option<Option<String>>, u64), FileError> {
        self.session_facts_sync(key)
    }

    pub fn session_facts_sync(
        &self,
        key: &str,
    ) -> Result<(Option<Option<String>>, u64), FileError> {
        let skeleton = self.entry_skeleton_sync(key)?;
        let mut leaf: Option<&str> = None;
        let mut nodes: std::collections::HashMap<&str, (Option<&str>, bool)> =
            std::collections::HashMap::new();
        for row in &skeleton {
            match row.kind.as_str() {
                "lane" if row.lane.as_deref() == Some("main") => {
                    leaf = row.leaf_id.as_deref();
                }
                "entry" if row.lane.as_deref() == Some("main") => {
                    if let Some(id) = row.id.as_deref() {
                        leaf = Some(id);
                    }
                }
                _ => {}
            }
            if row.kind == "entry" {
                if let Some(id) = row.id.as_deref() {
                    nodes.insert(
                        id,
                        (
                            row.parent_id.as_deref(),
                            row.entry_type.as_deref() == Some("message"),
                        ),
                    );
                }
            }
        }
        let mut count = 0u64;
        let mut cursor = leaf;
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = cursor {
            if !seen.insert(id) {
                break;
            }
            let Some((parent, is_msg)) = nodes.get(id) else {
                break;
            };
            if *is_msg {
                count += 1;
            }
            cursor = *parent;
        }
        // 名称：从尾部找最后一条 name fact（fact 行很少，命中即停）。
        let mut name: Option<Option<String>> = None;
        for row in skeleton.iter().rev() {
            if row.kind != "fact" {
                continue;
            }
            let (rows, _) = self.entry_page_sync(key, row.ord, 1)?;
            let Some(bytes) = rows.first().map(|row| row.bytes.as_slice()) else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
                continue;
            };
            if value.get("fact").and_then(|v| v.as_str()) != Some("name") {
                continue;
            }
            name = Some(
                value
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            );
            break;
        }
        Ok((name, count))
    }

    /// 全部骨架行（不含 payload）：两阶段查询的第一阶段。
    ///
    /// 不复制 payload（`EntryRow` 会 `to_vec`）；BLOB 旧文件仍整块解析。
    pub fn entry_skeleton_sync(
        &self,
        key: &str,
    ) -> Result<Vec<crate::jsonl_segment::EntryMetaRow>, FileError> {
        use crate::jsonl_segment::EntryMetaRow;
        if !self.is_segmented(key)? {
            let Some((bytes, _)) = self.read_file(key)? else {
                return Ok(Vec::new());
            };
            return Ok(crate::jsonl_segment::split_segment_lines(&bytes, key)?
                .iter()
                .enumerate()
                .map(|(ord, line)| EntryMetaRow::from_line(ord as u64, line))
                .collect());
        }
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for row in entries
            .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?
        {
            let (k, v) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            let (path, ord) = k.value();
            if path != key {
                break;
            }
            let (seq, kind, entry_type, parent_id, id, lane, leaf_id, bytes) = v.value();
            out.push(EntryMetaRow {
                ord,
                seq: (seq != u64::MAX).then_some(seq),
                kind: kind.to_string(),
                entry_type: (!entry_type.is_empty()).then(|| entry_type.to_string()),
                parent_id: (!parent_id.is_empty()).then(|| parent_id.to_string()),
                id: (!id.is_empty()).then(|| id.to_string()),
                lane: (!lane.is_empty()).then(|| lane.to_string()),
                leaf_id: (!leaf_id.is_empty()).then(|| leaf_id.to_string()),
                len: bytes.len() as u64,
            });
        }
        Ok(out)
    }

    /// `ord` 游标分页：`ord >= after_ord` 的最多 `limit` 行 + 下一页游标。
    /// 段化文件只读 `limit` 行；BLOB 文件整块解析（旧库未段化仍可用）。
    pub fn entry_page_sync(
        &self,
        key: &str,
        after_ord: u64,
        limit: usize,
    ) -> Result<(Vec<crate::jsonl_segment::EntryRow>, Option<u64>), FileError> {
        use crate::jsonl_segment::{EntryMetaRow, EntryRow};
        if !self.is_segmented(key)? {
            let Some((bytes, _)) = self.read_file(key)? else {
                return Ok((Vec::new(), None));
            };
            let lines = crate::jsonl_segment::split_segment_lines(&bytes, key)?;
            let rows: Vec<EntryRow> = lines
                .iter()
                .enumerate()
                .filter(|(ord, _)| *ord as u64 >= after_ord)
                .take(limit)
                .map(|(ord, line)| EntryRow {
                    meta: EntryMetaRow::from_line(ord as u64, line),
                    bytes: line.bytes.to_vec(),
                })
                .collect();
            let next = rows
                .last()
                .map(|row| row.meta.ord + 1)
                .filter(|next| (*next as usize) < lines.len());
            return Ok((rows, next));
        }
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for row in entries
            .range::<(&str, u64)>((key, after_ord)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?
        {
            if out.len() > limit {
                break;
            }
            let (k, v) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            let (path, ord) = k.value();
            if path != key {
                break;
            }
            let (seq, kind, entry_type, parent_id, id, lane, leaf_id, bytes) = v.value();
            out.push(EntryRow {
                meta: EntryMetaRow {
                    ord,
                    seq: (seq != u64::MAX).then_some(seq),
                    kind: kind.to_string(),
                    entry_type: (!entry_type.is_empty()).then(|| entry_type.to_string()),
                    parent_id: (!parent_id.is_empty()).then(|| parent_id.to_string()),
                    id: (!id.is_empty()).then(|| id.to_string()),
                    lane: (!lane.is_empty()).then(|| lane.to_string()),
                    leaf_id: (!leaf_id.is_empty()).then(|| leaf_id.to_string()),
                    len: bytes.len() as u64,
                },
                bytes: bytes.to_vec(),
            });
        }
        let next = if out.len() > limit {
            out.truncate(limit);
            out.last().map(|row| row.meta.ord + 1)
        } else {
            None
        };
        Ok((out, next))
    }

    fn is_segmented(&self, key: &str) -> Result<bool, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        Ok(txn
            .open_table(SEGMENTED)
            .ok()
            .map(|table| table.get(key).ok().flatten().is_some())
            .unwrap_or(false))
    }

    /// Sync 前缀键列举：从 prefix 起有序扫到不再匹配（redb 无 LIKE）。
    pub fn list_file_keys_prefix_sync(&self, prefix: &str) -> Result<Vec<String>, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                prefix,
                format!("redb fs: read: {e}"),
            )
        })?;
        let table = txn.open_table(FILES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                prefix,
                format!("redb fs: table: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for row in table.range::<&str>(prefix..).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                prefix,
                format!("redb fs: range: {e}"),
            )
        })? {
            let (key, _) =
                row.map_err(|e| err(FileErrorCode::Unknown, prefix, format!("redb fs: row: {e}")))?;
            let key = key.value();
            if !key.starts_with(prefix) {
                break;
            }
            out.push(key.to_string());
        }
        out.sort();
        Ok(out)
    }

    /// Sync 判断逻辑目录。
    pub fn is_dir_sync(&self, key: &str) -> Result<bool, FileError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: read: {e}")))?;
        let table = txn
            .open_table(DIRS)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: dirs: {e}")))?;
        Ok(table
            .get(key)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: dirs: {e}")))?
            .is_some())
    }

    /// Sync 判断写者租约是否被持有且未过期。
    pub fn lease_held_sync(&self, key: &str, now_ms: i64) -> Result<bool, FileError> {
        let txn = self
            .db
            .begin_read()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: read: {e}")))?;
        let table = txn
            .open_table(LEASES)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: leases: {e}")))?;
        let expires = table
            .get(key)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: lease: {e}")))?
            .map(|v| v.value().1);
        Ok(expires.is_some_and(|expires| expires > now_ms))
    }

    /// Sync 建目录（宿主写完库键后补逻辑目录）。
    pub fn create_dir_sync(&self, key: &str) -> Result<(), FileError> {
        dirs_insert(self, key)
    }

    fn offsets_valid(&self, key: &str) -> Result<bool, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let table = txn.open_table(ENTRY_OFFSETS_VALID).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: offsets valid: {e}"),
            )
        })?;
        Ok(table
            .get(key)
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets valid: {e}"),
                )
            })?
            .is_some())
    }

    /// 为旧库一次性建立行偏移索引（读整段一次，随后范围读只碰重叠行）。
    fn ensure_offsets(&self, key: &str) -> Result<(), FileError> {
        if self.offsets_valid(key)? {
            return Ok(());
        }
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        {
            let entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            let mut offsets = txn.open_table(ENTRY_OFFSETS).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets: {e}"),
                )
            })?;
            let mut off = 0u64;
            for row in entries
                .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: entries: {e}"),
                    )
                })?
            {
                let (k, value) = row.map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
                if k.value().0 != key {
                    break;
                }
                offsets.insert(&(key, k.value().1), off).map_err(|e| {
                    err(FileErrorCode::Unknown, key, format!("redb fs: offset: {e}"))
                })?;
                off += value.value().7.len() as u64;
            }
            txn.open_table(ENTRY_OFFSETS_VALID)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: offsets valid: {e}"),
                    )
                })?
                .insert(key, ())
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: offsets valid: {e}"),
                    )
                })?;
        }
        txn.commit()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: commit: {e}")))
    }

    /// 行/偏移被改写又没同步维护索引时，丢掉 valid 标记让下次读重建。
    fn invalidate_offsets(txn: &redb::WriteTransaction, key: &str) -> Result<(), FileError> {
        txn.open_table(ENTRY_OFFSETS_VALID)
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets valid: {e}"),
                )
            })
            .and_then(|mut table| {
                table.remove(key).map(|_| ()).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: offsets valid: {e}"),
                    )
                })
            })
    }

    /// Sync 区间读取（摘要尾窗）：段化文件从尾部按行覆盖，BLOB 整值切片。
    pub fn read_bytes_range_sync(
        &self,
        key: &str,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, FileError> {
        if !self.is_segmented(key)? {
            return Ok(self.read_file(key)?.map(|(bytes, _)| {
                let start = (offset as usize).min(bytes.len());
                let end = start.saturating_add(len).min(bytes.len());
                bytes[start..end].to_vec()
            }));
        }
        let Some((size, _)) = self.file_meta_sync(key)? else {
            return Ok(None);
        };
        if !self.offsets_valid(key)? {
            self.ensure_offsets(key)?;
        }
        let end = offset.saturating_add(len as u64).min(size);
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let offsets = txn.open_table(ENTRY_OFFSETS).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: offsets: {e}"),
            )
        })?;
        // 只取与 [offset,end) 重叠的行：行体结束位置 = 下一行起点（末行 = 文件尾）。
        let mut starts: Vec<(u64, u64)> = Vec::new();
        for row in offsets
            .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets: {e}"),
                )
            })?
        {
            let (k, off) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets: {e}"),
                )
            })?;
            if k.value().0 != key {
                break;
            }
            let start = off.value();
            if start >= end {
                break;
            }
            starts.push((k.value().1, start));
        }
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for (i, (ord, start)) in starts.iter().enumerate() {
            let body_end = starts.get(i + 1).map(|(_, s)| *s).unwrap_or(size);
            if body_end <= offset {
                continue;
            }
            let Some(value) = entries
                .get(&(key, *ord))
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: entry: {e}")))?
            else {
                continue;
            };
            let bytes = value.value().7;
            RANGE_BODY_BYTES.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            let from = offset.saturating_sub(*start) as usize;
            let to = (end.saturating_sub(*start) as usize).min(bytes.len());
            if from < to {
                out.extend_from_slice(&bytes[from..to]);
            }
        }
        Ok(Some(out))
    }

    /// 读事务内的 (size, mtime, segmented)；表缺失 = 没有这个键。
    fn meta_in_txn(
        txn: &redb::ReadTransaction,
        key: &str,
    ) -> Result<Option<(u64, i64, bool)>, FileError> {
        let files = match txn.open_table(FILES) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => {
                return Err(err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: table: {e}"),
                ));
            }
        };
        let Some(row) = files
            .get(key)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: get: {e}")))?
        else {
            return Ok(None);
        };
        let (blob, mtime) = row.value();
        let segmented = txn
            .open_table(SEGMENTED)
            .ok()
            .and_then(|table| table.get(key).ok().flatten())
            .is_some();
        if !segmented {
            return Ok(Some((blob.len() as u64, mtime, false)));
        }
        let size = txn
            .open_table(SIZES)
            .ok()
            .and_then(|table| table.get(key).ok().flatten().map(|v| v.value()))
            .unwrap_or(blob.len() as u64);
        Ok(Some((size, mtime, true)))
    }

    /// 读事务内取全文（段化 = 拼行，BLOB = 原值）。
    fn read_all_in_txn(
        txn: &redb::ReadTransaction,
        key: &str,
        segmented: bool,
    ) -> Result<Option<Vec<u8>>, FileError> {
        if !segmented {
            let files = txn
                .open_table(FILES)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: table: {e}")))?;
            return Ok(files
                .get(key)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: get: {e}")))?
                .map(|row| row.value().0.to_vec()));
        }
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for row in entries
            .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?
        {
            let (k, value) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            if k.value().0 != key {
                break;
            }
            out.extend_from_slice(value.value().7);
        }
        Ok(Some(out))
    }

    /// 读事务内取重叠行区间（只用于段化文件）。
    fn range_in_txn(
        txn: &redb::ReadTransaction,
        key: &str,
        size: u64,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, FileError> {
        if !Self::offsets_valid_txn(txn, key)? {
            // 旧索引：在独立写事务里补建后重开读事务由调用方保证；这里只读。
        }
        let end = offset.saturating_add(len as u64).min(size);
        let offsets = txn.open_table(ENTRY_OFFSETS).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: offsets: {e}"),
            )
        })?;
        let mut starts: Vec<(u64, u64)> = Vec::new();
        for row in offsets
            .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets: {e}"),
                )
            })?
        {
            let (k, off) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets: {e}"),
                )
            })?;
            if k.value().0 != key {
                break;
            }
            let start = off.value();
            if start >= end {
                break;
            }
            starts.push((k.value().1, start));
        }
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for (i, (ord, start)) in starts.iter().enumerate() {
            let body_end = starts.get(i + 1).map(|(_, s)| *s).unwrap_or(size);
            if body_end <= offset {
                continue;
            }
            let Some(value) = entries
                .get(&(key, *ord))
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: entry: {e}")))?
            else {
                continue;
            };
            let bytes = value.value().7;
            let from = offset.saturating_sub(*start) as usize;
            let to = (end.saturating_sub(*start) as usize).min(bytes.len());
            if from < to {
                out.extend_from_slice(&bytes[from..to]);
            }
        }
        Ok(out)
    }

    fn offsets_valid_txn(txn: &redb::ReadTransaction, key: &str) -> Result<bool, FileError> {
        Ok(txn
            .open_table(ENTRY_OFFSETS_VALID)
            .ok()
            .and_then(|table| table.get(key).ok().flatten())
            .is_some())
    }

    /// Sync write (import/migration paths).
    pub fn write_bytes_sync(&self, key: &str, bytes: &[u8]) -> Result<(), FileError> {
        self.write_bytes(key, bytes)
    }

    /// Sync (size, mtime) for the host index cache key. Reads only metadata:
    /// segmented files take the maintained size, blobs their value length.
    pub fn file_meta_sync(&self, key: &str) -> Result<Option<(u64, i64)>, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let table = match txn.open_table(FILES) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => {
                return Err(err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: table: {e}"),
                ));
            }
        };
        let Some(row) = table
            .get(key)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: get: {e}")))?
        else {
            return Ok(None);
        };
        let (blob_len, mtime) = row.value();
        let segmented = txn
            .open_table(SEGMENTED)
            .ok()
            .map(|table| table.get(key).ok().flatten().is_some())
            .unwrap_or(false);
        if !segmented {
            return Ok(Some((blob_len.len() as u64, mtime)));
        }
        let size = txn
            .open_table(SIZES)
            .ok()
            .and_then(|table| table.get(key).ok().flatten().map(|v| v.value()))
            .unwrap_or(blob_len.len() as u64);
        Ok(Some((size, mtime)))
    }

    /// Sync listing of every stored file key (host session index).
    pub fn list_file_keys_sync(&self) -> Result<Vec<String>, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                "",
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let mut out = Vec::new();
        if let Ok(table) = txn.open_table(FILES) {
            for row in table
                .iter()
                .map_err(|e| err(FileErrorCode::Unknown, "", format!("redb fs: iter: {e}")))?
            {
                let (k, _) =
                    row.map_err(|e| err(FileErrorCode::Unknown, "", format!("redb fs: row: {e}")))?;
                out.push(k.value().to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    /// Open an in-memory-ish database file for tests (caller passes a temp path).
    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    fn read_file(&self, key: &str) -> Result<Option<(Vec<u8>, i64)>, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let table = match txn.open_table(FILES) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => {
                return Err(err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: table: {e}"),
                ));
            }
        };
        let row = table
            .get(key)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: get: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mtime = row.value().1;
        drop(row);
        let segmented = txn
            .open_table(SEGMENTED)
            .ok()
            .map(|table| table.get(key).ok().flatten().is_some())
            .unwrap_or(false);
        if !segmented {
            let table = txn
                .open_table(FILES)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: table: {e}")))?;
            let row = table
                .get(key)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: get: {e}")))?
                .ok_or_else(|| err(FileErrorCode::NotFound, key, "file vanished"))?;
            return Ok(Some((row.value().0.to_vec(), mtime)));
        }
        let entries = txn.open_table(ENTRIES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: entries: {e}"),
            )
        })?;
        let mut out = Vec::new();
        for row in entries
            .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?
        {
            let (k, value) = row.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            if k.value().0 != key {
                break;
            }
            out.extend_from_slice(value.value().7);
        }
        Ok(Some((out, mtime)))
    }

    fn is_dir(&self, key: &str) -> Result<bool, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        match txn.open_table(DIRS) {
            Ok(table) => Ok(table
                .get(key)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: dir get: {e}"),
                    )
                })?
                .is_some()),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
            Err(e) => Err(err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: dirs: {e}"),
            )),
        }
    }

    fn write_bytes(&self, key: &str, bytes: &[u8]) -> Result<(), FileError> {
        crate::check_size(bytes.len() as u64, key)?;
        let segmented_key = crate::jsonl_segment::is_segmented_key(key);
        let lines = if segmented_key {
            crate::jsonl_segment::split_segment_lines(bytes, key)?
        } else {
            Vec::new()
        };
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        {
            let mut table = txn
                .open_table(FILES)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: table: {e}")))?;
            let stored: &[u8] = if segmented_key { b"" } else { bytes };
            table
                .insert(key, (stored, self.next_mtime()))
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: insert: {e}")))?;
        }
        {
            let mut offsets = txn.open_table(ENTRY_OFFSETS).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets: {e}"),
                )
            })?;
            let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            // 清掉该键既有行。
            let mut stale: Vec<u64> = Vec::new();
            for row in entries
                .range::<(&str, u64)>((key, 0u64)..=(key, u64::MAX))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: entries: {e}"),
                    )
                })?
            {
                let (k, _) = row.map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
                if k.value().0 != key {
                    break;
                }
                stale.push(k.value().1);
            }
            for ord in stale {
                entries.remove(&(key, ord)).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
            }
            for (ord, line) in lines.iter().enumerate() {
                let off = lines
                    .iter()
                    .take(ord)
                    .map(|l| l.bytes.len() as u64)
                    .sum::<u64>();
                Self::insert_line(&mut entries, key, ord as u64, off, line, Some(&mut offsets))?;
            }
        }
        {
            let mut segmented = txn.open_table(SEGMENTED).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: segmented: {e}"),
                )
            })?;
            if segmented_key {
                segmented.insert(key, ()).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: segmented: {e}"),
                    )
                })?;
            } else {
                segmented.remove(key).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("redb fs: segmented: {e}"),
                    )
                })?;
            }
            let mut sizes = txn
                .open_table(SIZES)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: sizes: {e}")))?;
            sizes
                .insert(key, bytes.len() as u64)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: sizes: {e}")))?;
        }
        txn.open_table(ENTRY_OFFSETS_VALID)
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets valid: {e}"),
                )
            })?
            .insert(key, ())
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("redb fs: offsets valid: {e}"),
                )
            })?;
        txn.commit()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: commit: {e}")))
    }

    fn insert_line(
        table: &mut redb::Table<
            '_,
            (&'static str, u64),
            (
                u64,
                &'static str,
                &'static str,
                &'static str,
                &'static str,
                &'static str,
                &'static str,
                &'static [u8],
            ),
        >,
        key: &str,
        ord: u64,
        off: u64,
        line: &crate::jsonl_segment::SegmentLine<'_>,
        offsets: Option<&mut redb::Table<'_, (&str, u64), u64>>,
    ) -> Result<(), FileError> {
        if let Some(offsets) = offsets {
            offsets
                .insert(&(key, ord), off)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: offset: {e}")))?;
        }
        table
            .insert(
                &(key, ord),
                (
                    line.seq.unwrap_or(u64::MAX),
                    line.kind,
                    line.entry_type.as_deref().unwrap_or(""),
                    line.parent_id.as_deref().unwrap_or(""),
                    line.id.as_deref().unwrap_or(""),
                    line.lane.as_deref().unwrap_or(""),
                    line.leaf_id.as_deref().unwrap_or(""),
                    line.bytes,
                ),
            )
            .map(|_| ())
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: entry: {e}")))
    }

    fn simple_write(
        &self,
        f: impl FnOnce(
            &mut redb::Table<'_, &'static str, (&'static [u8], i64)>,
        ) -> Result<(), FileError>,
        key: &str,
    ) -> Result<(), FileError> {
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        {
            let mut table = txn
                .open_table(FILES)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: table: {e}")))?;
            f(&mut table)?;
        }
        txn.commit()
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: commit: {e}")))
    }

    fn keys_with_prefix(&self, prefix: &str) -> Result<Vec<(String, i64)>, FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                prefix,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let mut out = Vec::new();
        if let Ok(table) = txn.open_table(FILES) {
            for row in table.iter().map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    prefix,
                    format!("redb fs: iter: {e}"),
                )
            })? {
                let (k, v) = row.map_err(|e| {
                    err(FileErrorCode::Unknown, prefix, format!("redb fs: row: {e}"))
                })?;
                let key = k.value();
                if key.starts_with(prefix) {
                    out.push((key.to_string(), v.value().1));
                }
            }
        }
        if let Ok(table) = txn.open_table(DIRS) {
            for row in table.iter().map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    prefix,
                    format!("redb fs: dir iter: {e}"),
                )
            })? {
                let (k, _) = row.map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        prefix,
                        format!("redb fs: dir row: {e}"),
                    )
                })?;
                let key = k.value();
                if key.starts_with(prefix) {
                    out.push((key.to_string(), 0));
                }
            }
        }
        Ok(out)
    }

    /// 单调递增 mtime（毫秒）。
    fn next_mtime(&self) -> i64 {
        let now = now_ms();
        let mut previous = self.last_mtime.load(Ordering::SeqCst);
        loop {
            let next = now.max(previous + 1);
            match self.last_mtime.compare_exchange(
                previous,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return next,
                Err(actual) => previous = actual,
            }
        }
    }

    fn temp_name(&self, prefix: &str) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{n}", std::process::id())
    }

    fn finish_segmented_append(
        txn: redb::WriteTransaction,
        path: &str,
        size: u64,
        mtime: i64,
    ) -> Result<(), FileError> {
        {
            let mut table = txn
                .open_table(FILES)
                .map_err(|e| err(FileErrorCode::Unknown, path, format!("redb fs: table: {e}")))?;
            table.insert(path, (b"".as_slice(), mtime)).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    path,
                    format!("redb fs: append: {e}"),
                )
            })?;
            let mut segmented = txn.open_table(SEGMENTED).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    path,
                    format!("redb fs: segmented: {e}"),
                )
            })?;
            segmented.insert(path, ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    path,
                    format!("redb fs: segmented: {e}"),
                )
            })?;
            let mut sizes = txn
                .open_table(SIZES)
                .map_err(|e| err(FileErrorCode::Unknown, path, format!("redb fs: sizes: {e}")))?;
            sizes
                .insert(path, size)
                .map_err(|e| err(FileErrorCode::Unknown, path, format!("redb fs: sizes: {e}")))?;
        }
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                path,
                format!("redb fs: commit: {e}"),
            )
        })
    }
}

/// 稳定代际读取器：打开时拷贝一份快照（redb 读事务是一致的）。
pub struct RedbReader {
    bytes: Vec<u8>,
}

#[async_trait]
impl ReadFile for RedbReader {
    async fn read_all(&self) -> Result<Vec<u8>, FileError> {
        Ok(self.bytes.clone())
    }
    async fn read_range(&self, offset: u64, length: usize) -> Result<Vec<u8>, FileError> {
        let start = offset as usize;
        self.bytes
            .get(start..start + length)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| FileError::new(FileErrorCode::Unknown, "short range"))
    }
    async fn byte_len(&self) -> Result<Option<u64>, FileError> {
        Ok(Some(self.bytes.len() as u64))
    }
}

/// 单写者追加句柄（复用 append_file 的原子追加）。
struct RedbAppend {
    fs: RedbFs,
    path: String,
}

#[async_trait]
impl AppendFile for RedbAppend {
    async fn append(&mut self, bytes: &[u8]) -> Result<(), FileError> {
        self.fs
            .append_file(&self.path, FileContent::Bytes(bytes.to_vec()), None)
            .await
    }
}

#[async_trait]
impl FileSystem for RedbFs {
    fn cwd(&self) -> &Path {
        &self.cwd
    }

    async fn absolute_path(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        let raw = path.trim();
        let p = Path::new(raw);
        let absolute = p.is_absolute()
            || raw.starts_with("//")
            || (raw.len() >= 3
                && raw.as_bytes()[1] == b':'
                && (raw.as_bytes()[2] == b'/' || raw.as_bytes()[2] == b'\\'));
        let resolved = if absolute {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        };
        Ok(PathBuf::from(normalize(&resolved)))
    }

    async fn join_path(
        &self,
        parts: &[&str],
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        let mut buf = PathBuf::new();
        for part in parts {
            buf.push(part);
        }
        Ok(PathBuf::from(normalize(&buf)))
    }

    async fn read_text_file(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<String, FileError> {
        let path = crate::fs_key(path);
        let (bytes, _) = self
            .read_file(&path)?
            .ok_or_else(|| err(FileErrorCode::NotFound, &path, "file not found"))?;
        String::from_utf8(bytes)
            .map_err(|e| err(FileErrorCode::Invalid, &path, format!("not utf-8: {e}")))
    }

    async fn read_text_lines(
        &self,
        path: &str,
        max_lines: Option<usize>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<String>, FileError> {
        let text = self.read_text_file(path, cancel).await?;
        let mut lines: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
        if let Some(max) = max_lines {
            if max == 0 {
                return Ok(Vec::new());
            }
            lines.truncate(max);
        }
        Ok(lines)
    }

    async fn read_binary_file(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        let path = crate::fs_key(path);
        self.read_file(&path)?
            .map(|(bytes, _)| bytes)
            .ok_or_else(|| err(FileErrorCode::NotFound, &path, "file not found"))
    }

    async fn read_range(
        &self,
        path: &str,
        offset: u64,
        length: usize,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        let path = crate::fs_key(path);
        self.read_bytes_range_sync(&path, offset, length)?
            .ok_or_else(|| err(FileErrorCode::Unknown, &path, "short range"))
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.write_bytes(&path, content.as_bytes())
    }

    async fn write_new_file(
        &self,
        path: &str,
        content: FileContent,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        if self.read_file(&path)?.is_some() || self.is_dir(&path)? {
            return Err(err(FileErrorCode::Invalid, &path, "file already exists"));
        }
        self.write_bytes(&path, content.as_bytes())
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        let _ = cancel;
        let bytes = content.as_bytes();
        let meta = self.file_meta_sync(&path)?;
        let current = meta.map(|(size, _)| size).unwrap_or(0);
        crate::check_size(current + bytes.len() as u64, &path)?;
        let already_segmented = self.is_segmented(&path)?;
        let segmented = crate::jsonl_segment::is_segmented_key(&path) || already_segmented;
        if !segmented {
            let txn = self.db.begin_write().map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: write txn: {e}"),
                )
            })?;
            {
                let mut table = txn.open_table(FILES).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: table: {e}"),
                    )
                })?;
                let existing = table
                    .get(&*path)
                    .map_err(|e| err(FileErrorCode::Unknown, &path, format!("redb fs: get: {e}")))?
                    .map(|v| v.value().0.to_vec())
                    .unwrap_or_default();
                let mut merged = existing;
                merged.extend_from_slice(bytes);
                table
                    .insert(&*path, (merged.as_slice(), self.next_mtime()))
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &path,
                            format!("redb fs: append: {e}"),
                        )
                    })?;
                drop(merged);
                let mut sizes = txn.open_table(SIZES).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: sizes: {e}"),
                    )
                })?;
                sizes
                    .insert(&*path, current + bytes.len() as u64)
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &path,
                            format!("redb fs: sizes: {e}"),
                        )
                    })?;
            }
            return txn.commit().map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: commit: {e}"),
                )
            });
        }
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        let mut next_ord = 0u64;
        {
            let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            let mut offsets = txn.open_table(ENTRY_OFFSETS).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: offsets: {e}"),
                )
            })?;
            if !already_segmented {
                // 旧库整块 BLOB 首次追加：一次性转行表（此后不再整块重写）。
                let existing = txn
                    .open_table(FILES)
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &path,
                            format!("redb fs: table: {e}"),
                        )
                    })?
                    .get(&*path)
                    .map_err(|e| err(FileErrorCode::Unknown, &path, format!("redb fs: get: {e}")))?
                    .map(|v| v.value().0.to_vec())
                    .unwrap_or_default();
                let mut off = 0u64;
                for (ord, line) in crate::jsonl_segment::split_segment_lines(&existing, &path)?
                    .iter()
                    .enumerate()
                {
                    Self::insert_line(
                        &mut entries,
                        &path,
                        ord as u64,
                        off,
                        line,
                        Some(&mut offsets),
                    )?;
                    off += line.bytes.len() as u64;
                }
                next_ord = 0;
                for row in entries
                    .range::<(&str, u64)>((path.as_str(), 0u64)..=(path.as_str(), u64::MAX))
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &path,
                            format!("redb fs: entries: {e}"),
                        )
                    })?
                {
                    let (k, _) = row.map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &path,
                            format!("redb fs: entries: {e}"),
                        )
                    })?;
                    if k.value().0 != path {
                        break;
                    }
                    next_ord = k.value().1 + 1;
                }
            } else {
                // 最后一行（用于无换行残行合并）。先拷出再改表：Range 借用
                // entries，insert 需要 &mut。
                let last: Option<(u64, Vec<u8>)> = {
                    let mut range = entries
                        .range::<(&str, u64)>((path.as_str(), 0u64)..=(path.as_str(), u64::MAX))
                        .map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &path,
                                format!("redb fs: entries: {e}"),
                            )
                        })?;
                    match range.next_back() {
                        Some(row) => {
                            let (k, v) = row.map_err(|e| {
                                err(
                                    FileErrorCode::Unknown,
                                    &path,
                                    format!("redb fs: entries: {e}"),
                                )
                            })?;
                            if k.value().0 == path {
                                Some((k.value().1, v.value().7.to_vec()))
                            } else {
                                None
                            }
                        }
                        None => None,
                    }
                };
                if let Some((ord, last_bytes)) = last {
                    next_ord = ord + 1;
                    if !last_bytes.ends_with(b"\n") {
                        if let Some(pos) = bytes.iter().position(|byte| *byte == b'\n') {
                            let line_off = current.saturating_sub(last_bytes.len() as u64);
                            let mut merged = last_bytes;
                            merged.extend_from_slice(&bytes[..=pos]);
                            let line = crate::jsonl_segment::split_segment_lines(&merged, &path)?
                                .into_iter()
                                .next()
                                .ok_or_else(|| {
                                    err(FileErrorCode::Unknown, &path, "merged entry vanished")
                                })?;
                            Self::insert_line(
                                &mut entries,
                                &path,
                                ord,
                                line_off,
                                &line,
                                Some(&mut offsets),
                            )?;
                            let mut line_off = current + (pos as u64 + 1);
                            for line in
                                crate::jsonl_segment::split_segment_lines(&bytes[pos + 1..], &path)?
                            {
                                Self::insert_line(
                                    &mut entries,
                                    &path,
                                    next_ord,
                                    line_off,
                                    &line,
                                    Some(&mut offsets),
                                )?;
                                next_ord += 1;
                                line_off += line.bytes.len() as u64;
                            }
                        } else {
                            let line_off = current.saturating_sub(last_bytes.len() as u64);
                            let mut merged = last_bytes;
                            merged.extend_from_slice(bytes);
                            let line = crate::jsonl_segment::split_segment_lines(&merged, &path)?
                                .into_iter()
                                .next()
                                .ok_or_else(|| {
                                    err(FileErrorCode::Unknown, &path, "merged entry vanished")
                                })?;
                            Self::insert_line(
                                &mut entries,
                                &path,
                                ord,
                                line_off,
                                &line,
                                Some(&mut offsets),
                            )?;
                        }
                        drop(offsets);
                        drop(entries);
                        txn.open_table(ENTRY_OFFSETS_VALID)
                            .map_err(|e| {
                                err(
                                    FileErrorCode::Unknown,
                                    &path,
                                    format!("redb fs: offsets valid: {e}"),
                                )
                            })?
                            .insert(&*path, ())
                            .map_err(|e| {
                                err(
                                    FileErrorCode::Unknown,
                                    &path,
                                    format!("redb fs: offsets valid: {e}"),
                                )
                            })?;
                        return Self::finish_segmented_append(
                            txn,
                            &path,
                            current + bytes.len() as u64,
                            self.next_mtime(),
                        );
                    }
                }
            }
            let mut consumed = 0u64;
            for line in crate::jsonl_segment::split_segment_lines(bytes, &path)? {
                Self::insert_line(
                    &mut entries,
                    &path,
                    next_ord,
                    current + consumed,
                    &line,
                    Some(&mut offsets),
                )?;
                consumed += line.bytes.len() as u64;
                next_ord += 1;
            }
        }
        txn.open_table(ENTRY_OFFSETS_VALID)
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: offsets valid: {e}"),
                )
            })?
            .insert(&*path, ())
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: offsets valid: {e}"),
                )
            })?;
        Self::finish_segmented_append(txn, &path, current + bytes.len() as u64, self.next_mtime())
    }

    async fn try_acquire_writer_lease(
        &self,
        path: &str,
    ) -> Result<Option<Box<dyn WriterLease>>, FileError> {
        let owner = format!("{}-{}", std::process::id(), now_ms());
        let expires = now_ms() + LEASE_TTL_MS;
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: lease txn: {e}"),
            )
        })?;
        {
            let mut table = txn.open_table(LEASES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: leases: {e}"),
                )
            })?;
            let existing = table
                .get(&*path)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: lease get: {e}"),
                    )
                })?
                .map(|v| {
                    let (owner, expires) = v.value();
                    (owner.to_string(), expires)
                });
            if let Some((_, held_until)) = &existing {
                if *held_until > now_ms() {
                    return Err(err(
                        FileErrorCode::PermissionDenied,
                        path,
                        "writer lease is held by another owner",
                    ));
                }
            }
            table
                .insert(&*path, (owner.as_str(), expires))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: lease set: {e}"),
                    )
                })?;
        }
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: lease commit: {e}"),
            )
        })?;
        Ok(Some(Box::new(RedbLease {
            db: Arc::clone(&self.db),
            path: path.to_string(),
            owner,
        })))
    }

    async fn open_read_file(&self, path: &str) -> Result<Option<Arc<dyn ReadFile>>, FileError> {
        let path = crate::fs_key(path);
        let meta = self.file_meta_sync(&path)?;
        let len = meta.map(|(size, _)| size).unwrap_or(0);
        let generation = meta.map(|(_, mtime)| mtime);
        if self.is_segmented(&path)? {
            self.ensure_offsets(&path)?;
        }
        let fs: Arc<dyn FileSystem> = Arc::new(self.clone());
        Ok(Some(Arc::new(
            crate::env::RangeReader::new(fs, path, len).with_generation(generation),
        )))
    }

    async fn generation(&self, path: &str) -> Result<Option<i64>, FileError> {
        let key = crate::fs_key(path);
        Ok(self.file_meta_sync(&key)?.map(|(_, mtime)| mtime))
    }
    async fn read_all_checked(
        &self,
        path: &str,
        expected: Option<i64>,
    ) -> Result<Vec<u8>, FileError> {
        let key = crate::fs_key(path);
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let Some((_, mtime, segmented)) = Self::meta_in_txn(&txn, &key)? else {
            return Err(err(FileErrorCode::Unknown, &key, "file not found"));
        };
        if let Some(expected) = expected {
            if mtime != expected {
                return Err(err(
                    FileErrorCode::Unknown,
                    &key,
                    format!("file replaced since open: {key}"),
                ));
            }
        }
        Self::read_all_in_txn(&txn, &key, segmented)?
            .ok_or_else(|| err(FileErrorCode::Unknown, &key, "file not found"))
    }

    async fn read_range_checked(
        &self,
        path: &str,
        offset: u64,
        length: usize,
        expected: Option<i64>,
    ) -> Result<Vec<u8>, FileError> {
        let key = crate::fs_key(path);
        if self.is_segmented(&key)? && !self.offsets_valid(&key)? {
            self.ensure_offsets(&key)?;
        }
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &key,
                format!("redb fs: read txn: {e}"),
            )
        })?;
        let Some((size, mtime, segmented)) = Self::meta_in_txn(&txn, &key)? else {
            return Err(err(FileErrorCode::Unknown, &key, "file not found"));
        };
        if let Some(expected) = expected {
            if mtime != expected {
                return Err(err(
                    FileErrorCode::Unknown,
                    &key,
                    format!("file replaced since open: {key}"),
                ));
            }
        }
        if !segmented {
            let files = txn
                .open_table(FILES)
                .map_err(|e| err(FileErrorCode::Unknown, &key, format!("redb fs: table: {e}")))?;
            let bytes = files
                .get(&*key)
                .map_err(|e| err(FileErrorCode::Unknown, &key, format!("redb fs: get: {e}")))?
                .map(|row| row.value().0.to_vec())
                .unwrap_or_default();
            let start = (offset as usize).min(bytes.len());
            let end = start.saturating_add(length).min(bytes.len());
            return Ok(bytes[start..end].to_vec());
        }
        Self::range_in_txn(&txn, &key, size, offset, length)
    }

    async fn open_append_file(&self, path: &str) -> Result<Option<Box<dyn AppendFile>>, FileError> {
        let path = crate::fs_key(path);
        Ok(Some(Box::new(RedbAppend {
            fs: self.clone(),
            path: path.to_string(),
        })))
    }

    async fn sync_file(
        &self,
        _path: &str,
        _data_only: bool,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        // redb commit() is the durability boundary for every write above.
        Ok(())
    }

    async fn sync_directory(
        &self,
        _path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        Ok(())
    }

    async fn sync_file_and_parent(
        &self,
        _path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        Ok(())
    }

    async fn truncate_file(
        &self,
        path: &str,
        len: u64,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        if !self.is_segmented(&path)? {
            return self.simple_write(
                |table| {
                    let current = table
                        .get(&*path)
                        .map_err(|e| {
                            err(FileErrorCode::Unknown, &path, format!("redb fs: get: {e}"))
                        })?
                        .map(|v| v.value().0.to_vec())
                        .ok_or_else(|| err(FileErrorCode::NotFound, &path, "file not found"))?;
                    let len = len as usize;
                    if len > current.len() {
                        return Err(err(
                            FileErrorCode::Invalid,
                            &path,
                            "truncate would grow the file",
                        ));
                    }
                    let sliced = current[..len].to_vec();
                    table
                        .insert(&*path, (sliced.as_slice(), self.next_mtime()))
                        .map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &path,
                                format!("redb fs: truncate: {e}"),
                            )
                        })?;
                    Ok(())
                },
                &path,
            );
        }
        let (size, _) = self
            .file_meta_sync(&path)?
            .ok_or_else(|| err(FileErrorCode::NotFound, &path, "file not found"))?;
        if len > size {
            return Err(err(
                FileErrorCode::Invalid,
                &path,
                "truncate would grow the file",
            ));
        }
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        {
            let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            let mut rows: Vec<(u64, Vec<u8>)> = Vec::new();
            for row in entries
                .range::<(&str, u64)>((path.as_str(), 0u64)..=(path.as_str(), u64::MAX))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: entries: {e}"),
                    )
                })?
            {
                let (k, v) = row.map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
                if k.value().0 != path {
                    break;
                }
                rows.push((k.value().1, v.value().7.to_vec()));
            }
            let mut covered = 0u64;
            let mut kept = 0u64;
            let mut cut: Option<u64> = None;
            for (ord, bytes) in &rows {
                let room = len.saturating_sub(covered) as usize;
                if bytes.len() > room {
                    let line = crate::jsonl_segment::split_segment_lines(&bytes[..room], &path)?
                        .into_iter()
                        .next()
                        .ok_or_else(|| err(FileErrorCode::Unknown, &path, "entry vanished"))?;
                    Self::insert_line(&mut entries, &path, *ord, 0, &line, None)?;
                    cut = Some(ord + 1);
                    break;
                }
                covered += bytes.len() as u64;
                kept += 1;
                if covered == len {
                    cut = Some(ord + 1);
                    break;
                }
            }
            let cut = cut.unwrap_or(kept);
            let stale: Vec<u64> = rows
                .iter()
                .map(|(ord, _)| *ord)
                .filter(|ord| *ord >= cut)
                .collect();
            for ord in stale {
                entries.remove(&(path.as_str(), ord)).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
            }
            Self::invalidate_offsets(&txn, &path)?;
            let mut sizes = txn.open_table(SIZES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: sizes: {e}"),
                )
            })?;
            sizes.insert(path.as_str(), len).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: sizes: {e}"),
                )
            })?;
            let mut files = txn.open_table(FILES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: table: {e}"),
                )
            })?;
            files
                .insert(path.as_str(), (b"".as_slice(), self.next_mtime()))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: truncate: {e}"),
                    )
                })?;
        }
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: commit: {e}"),
            )
        })
    }

    async fn rename_file(
        &self,
        source: &str,
        dest: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let source = crate::fs_key(source);
        let dest = crate::fs_key(dest);
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &source,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        let dest_segmented = crate::jsonl_segment::is_segmented_key(&dest);
        let source_segmented = self.is_segmented(&source)?;
        {
            let mut table = txn.open_table(FILES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &source,
                    format!("redb fs: table: {e}"),
                )
            })?;
            let entry = table
                .get(&*source)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &source,
                        format!("redb fs: get: {e}"),
                    )
                })?
                .map(|v| {
                    let (bytes, mtime) = v.value();
                    (bytes.to_vec(), mtime)
                })
                .ok_or_else(|| err(FileErrorCode::NotFound, &source, "file not found"))?;
            let materialize = source_segmented && !dest_segmented;
            let blob = if materialize {
                Some(
                    self.read_file(&source)?
                        .map(|(bytes, _)| bytes)
                        .unwrap_or_default(),
                )
            } else if !source_segmented && dest_segmented {
                Some(entry.0.clone())
            } else {
                None
            };
            let stored: Vec<u8> = if dest_segmented {
                Vec::new()
            } else {
                blob.clone().unwrap_or_else(|| entry.0.clone())
            };
            table
                .insert(&*dest, (stored.as_slice(), entry.1))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &dest,
                        format!("redb fs: insert: {e}"),
                    )
                })?;
            table.remove(&*source).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &source,
                    format!("redb fs: remove: {e}"),
                )
            })?;
            drop(table);
            let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &source,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            // 目标键既有行先清掉（目标可能已存在）。
            let stale: Vec<u64> = {
                let mut out = Vec::new();
                for row in entries
                    .range::<(&str, u64)>((dest.as_str(), 0u64)..=(dest.as_str(), u64::MAX))
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &dest,
                            format!("redb fs: entries: {e}"),
                        )
                    })?
                {
                    let (k, _) = row.map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &dest,
                            format!("redb fs: entries: {e}"),
                        )
                    })?;
                    if k.value().0 != dest {
                        break;
                    }
                    out.push(k.value().1);
                }
                out
            };
            for ord in stale {
                entries.remove(&(dest.as_str(), ord)).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &dest,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
            }
            if let Some(blob) = blob {
                if dest_segmented {
                    for (ord, line) in crate::jsonl_segment::split_segment_lines(&blob, &source)?
                        .iter()
                        .enumerate()
                    {
                        Self::insert_line(&mut entries, &dest, ord as u64, 0, line, None)?;
                    }
                } else if source_segmented {
                    // 段化 → BLOB：源行已物化进 dest，删掉源行。
                    let stale: Vec<u64> = {
                        let mut out = Vec::new();
                        for row in entries
                            .range::<(&str, u64)>(
                                (source.as_str(), 0u64)..=(source.as_str(), u64::MAX),
                            )
                            .map_err(|e| {
                                err(
                                    FileErrorCode::Unknown,
                                    &source,
                                    format!("redb fs: entries: {e}"),
                                )
                            })?
                        {
                            let (k, _) = row.map_err(|e| {
                                err(
                                    FileErrorCode::Unknown,
                                    &source,
                                    format!("redb fs: entries: {e}"),
                                )
                            })?;
                            if k.value().0 != source {
                                break;
                            }
                            out.push(k.value().1);
                        }
                        out
                    };
                    for ord in stale {
                        entries.remove(&(source.as_str(), ord)).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &source,
                                format!("redb fs: entries: {e}"),
                            )
                        })?;
                    }
                }
            } else if dest_segmented {
                let mut rows: Vec<(u64, Vec<u8>)> = Vec::new();
                for row in entries
                    .range::<(&str, u64)>((source.as_str(), 0u64)..=(source.as_str(), u64::MAX))
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &source,
                            format!("redb fs: entries: {e}"),
                        )
                    })?
                {
                    let (k, v) = row.map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &source,
                            format!("redb fs: entries: {e}"),
                        )
                    })?;
                    if k.value().0 != source {
                        break;
                    }
                    rows.push((k.value().1, v.value().7.to_vec()));
                }
                for (ord, _) in &rows {
                    entries.remove(&(source.as_str(), *ord)).map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &source,
                            format!("redb fs: entries: {e}"),
                        )
                    })?;
                }
                for (ord, bytes) in rows {
                    let line = crate::jsonl_segment::split_segment_lines(&bytes, &source)?
                        .into_iter()
                        .next()
                        .ok_or_else(|| err(FileErrorCode::Unknown, &source, "entry vanished"))?;
                    Self::insert_line(&mut entries, &dest, ord, 0, &line, None)?;
                }
            } else if !source_segmented {
                let rows: Vec<(
                    u64,
                    u64,
                    String,
                    String,
                    String,
                    String,
                    String,
                    String,
                    Vec<u8>,
                )> = {
                    let mut out = Vec::new();
                    for row in entries
                        .range::<(&str, u64)>((source.as_str(), 0u64)..=(source.as_str(), u64::MAX))
                        .map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &source,
                                format!("redb fs: entries: {e}"),
                            )
                        })?
                    {
                        let (k, v) = row.map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &source,
                                format!("redb fs: entries: {e}"),
                            )
                        })?;
                        if k.value().0 != source {
                            break;
                        }
                        let v = v.value();
                        out.push((
                            k.value().1,
                            v.0,
                            v.1.to_string(),
                            v.2.to_string(),
                            v.3.to_string(),
                            v.4.to_string(),
                            v.5.to_string(),
                            v.6.to_string(),
                            v.7.to_vec(),
                        ));
                    }
                    out
                };
                for (ord, seq, kind, entry_type, parent_id, id, lane, leaf_id, bytes) in rows {
                    entries
                        .insert(
                            &(dest.as_str(), ord),
                            (
                                seq,
                                kind.as_str(),
                                entry_type.as_str(),
                                parent_id.as_str(),
                                id.as_str(),
                                lane.as_str(),
                                leaf_id.as_str(),
                                bytes.as_slice(),
                            ),
                        )
                        .map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                &dest,
                                format!("redb fs: entries: {e}"),
                            )
                        })?;
                    entries.remove(&(source.as_str(), ord)).map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &source,
                            format!("redb fs: entries: {e}"),
                        )
                    })?;
                }
            }
            let mut segmented = txn.open_table(SEGMENTED).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &dest,
                    format!("redb fs: segmented: {e}"),
                )
            })?;
            segmented.remove(&*source).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &source,
                    format!("redb fs: segmented: {e}"),
                )
            })?;
            segmented.remove(&*dest).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &dest,
                    format!("redb fs: segmented: {e}"),
                )
            })?;
            if dest_segmented {
                segmented.insert(&*dest, ()).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &dest,
                        format!("redb fs: segmented: {e}"),
                    )
                })?;
            }
            let mut sizes = txn.open_table(SIZES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &source,
                    format!("redb fs: sizes: {e}"),
                )
            })?;
            let old_size = sizes
                .remove(&*source)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &source,
                        format!("redb fs: sizes: {e}"),
                    )
                })?
                .map(|v| v.value())
                .unwrap_or(0);
            sizes.remove(&*dest).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &dest,
                    format!("redb fs: sizes: {e}"),
                )
            })?;
            if dest_segmented || !source_segmented {
                sizes.insert(&*dest, old_size).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &dest,
                        format!("redb fs: sizes: {e}"),
                    )
                })?;
            }
        }
        Self::invalidate_offsets(&txn, &source)?;
        Self::invalidate_offsets(&txn, &dest)?;
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &source,
                format!("redb fs: commit: {e}"),
            )
        })
    }

    async fn file_info(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<FileInfo, FileError> {
        let path = crate::fs_key(path);
        if let Some((size, mtime)) = self.file_meta_sync(&path)? {
            return Ok(FileInfo {
                name: file_name_of(&path).to_string(),
                path: PathBuf::from(&path),
                kind: FileKind::File,
                size,
                mtime_ms: mtime,
            });
        }
        if self.is_dir(&path)? {
            return Ok(FileInfo {
                name: file_name_of(&path).to_string(),
                path: PathBuf::from(&path),
                kind: FileKind::Directory,
                size: 0,
                mtime_ms: 0,
            });
        }
        Err(err(FileErrorCode::NotFound, &path, "path not found"))
    }

    async fn list_dir(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<FileInfo>, FileError> {
        let path = crate::fs_key(path);
        let prefix = if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{path}/")
        };
        let mut out = Vec::new();
        for (key, mtime) in self.keys_with_prefix(&prefix)? {
            let rest = &key[prefix.len()..];
            if rest.is_empty() || rest.contains('/') {
                continue;
            }
            if self.is_dir(&key)? {
                out.push(FileInfo {
                    name: rest.to_string(),
                    path: PathBuf::from(&key),
                    kind: FileKind::Directory,
                    size: 0,
                    mtime_ms: 0,
                });
                continue;
            }
            let size = self
                .file_meta_sync(&key)?
                .map(|(size, _)| size)
                .unwrap_or(0);
            out.push(FileInfo {
                name: rest.to_string(),
                path: PathBuf::from(&key),
                kind: FileKind::File,
                size,
                mtime_ms: mtime,
            });
        }
        Ok(out)
    }

    async fn list_file_keys_recursive(&self) -> Result<Vec<String>, FileError> {
        self.list_file_keys_sync()
    }

    async fn has_file_with_suffix(
        &self,
        dir: &str,
        suffix: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<bool, FileError> {
        let dir = crate::fs_key(dir);
        let prefix = if dir.ends_with('/') {
            dir.to_string()
        } else {
            format!("{dir}/")
        };
        Ok(self
            .keys_with_prefix(&prefix)?
            .iter()
            .any(|(key, _)| key.ends_with(suffix)))
    }

    async fn canonical_path(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        Ok(PathBuf::from(normalize(Path::new(path))))
    }

    async fn exists(
        &self,
        path: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<bool, FileError> {
        let path = crate::fs_key(path);
        Ok(self.file_meta_sync(&path)?.is_some() || self.is_dir(&path)?)
    }

    async fn create_dir(
        &self,
        path: &str,
        recursive: bool,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        if recursive {
            for ancestor in crate::dir_prefixes(&path) {
                dirs_insert(self, &ancestor)?;
            }
            return Ok(());
        }
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        {
            let mut table = txn
                .open_table(DIRS)
                .map_err(|e| err(FileErrorCode::Unknown, &path, format!("redb fs: dirs: {e}")))?;
            table.insert(&*path, ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: mkdir: {e}"),
                )
            })?;
        }
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: commit: {e}"),
            )
        })
    }

    async fn remove(
        &self,
        path: &str,
        _recursive: bool,
        _force: bool,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        let txn = self.db.begin_write().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: write txn: {e}"),
            )
        })?;
        {
            let mut files = txn.open_table(FILES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: table: {e}"),
                )
            })?;
            files.remove(&*path).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: remove: {e}"),
                )
            })?;
            let mut entries = txn.open_table(ENTRIES).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: entries: {e}"),
                )
            })?;
            let mut stale: Vec<u64> = Vec::new();
            for row in entries
                .range::<(&str, u64)>((path.as_str(), 0u64)..=(path.as_str(), u64::MAX))
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: entries: {e}"),
                    )
                })?
            {
                let (k, _) = row.map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
                if k.value().0 != path {
                    break;
                }
                stale.push(k.value().1);
            }
            for ord in stale {
                entries.remove(&(path.as_str(), ord)).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: entries: {e}"),
                    )
                })?;
            }
            txn.open_table(SEGMENTED)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: segmented: {e}"),
                    )
                })?
                .remove(path.as_str())
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: segmented: {e}"),
                    )
                })?;
            txn.open_table(SIZES)
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: sizes: {e}"),
                    )
                })?
                .remove(path.as_str())
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("redb fs: sizes: {e}"),
                    )
                })?;
            let mut dirs = txn
                .open_table(DIRS)
                .map_err(|e| err(FileErrorCode::Unknown, &path, format!("redb fs: dirs: {e}")))?;
            dirs.remove(&*path).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("redb fs: rmdir: {e}"),
                )
            })?;
        }
        txn.commit().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("redb fs: commit: {e}"),
            )
        })
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        let key = normalize(&self.cwd.join(self.temp_name(prefix.unwrap_or("tmp-"))));
        self.create_dir(&key, false, None).await?;
        Ok(PathBuf::from(key))
    }

    async fn create_temp_file(
        &self,
        prefix: &str,
        suffix: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        let key = normalize(&self.cwd.join(format!("{}{suffix}", self.temp_name(prefix))));
        self.write_new_file(&key, FileContent::Bytes(Vec::new()), None)
            .await?;
        Ok(PathBuf::from(key))
    }

    async fn cleanup(&self) {}

    fn native_file_path(&self, _path: &str) -> Option<PathBuf> {
        None
    }
}

fn dirs_insert(fs: &RedbFs, key: &str) -> Result<(), FileError> {
    let txn = fs.db.begin_write().map_err(|e| {
        err(
            FileErrorCode::Unknown,
            key,
            format!("redb fs: dirs txn: {e}"),
        )
    })?;
    {
        let mut dirs = txn
            .open_table(DIRS)
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: dirs: {e}")))?;
        dirs.insert(key, ())
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("redb fs: dirs: {e}")))?;
    }
    txn.commit().map_err(|e| {
        err(
            FileErrorCode::Unknown,
            key,
            format!("redb fs: dirs commit: {e}"),
        )
    })
}

/// Lease guard: dropping it releases the row. `verify_fence` re-reads the row so
/// a stolen/expired lease fails closed before the next mutation.
struct RedbLease {
    db: Arc<Database>,
    path: String,
    owner: String,
}

impl WriterLease for RedbLease {
    fn verify_fence(&self) -> Result<(), FileError> {
        let txn = self.db.begin_read().map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &self.path,
                format!("redb fs: lease read: {e}"),
            )
        })?;
        let table = txn.open_table(LEASES).map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &self.path,
                format!("redb fs: leases: {e}"),
            )
        })?;
        let current = table
            .get(self.path.as_str())
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &self.path,
                    format!("redb fs: lease get: {e}"),
                )
            })?
            .map(|v| v.value().0.to_string());
        if current.as_deref() != Some(self.owner.as_str()) {
            return Err(err(
                FileErrorCode::PermissionDenied,
                &self.path,
                "writer lease lost",
            ));
        }
        Ok(())
    }
}

impl Drop for RedbLease {
    fn drop(&mut self) {
        let Ok(txn) = self.db.begin_write() else {
            return;
        };
        {
            let Ok(mut table) = txn.open_table(LEASES) else {
                return;
            };
            let ours = table
                .get(self.path.as_str())
                .ok()
                .flatten()
                .map(|v| v.value().0.to_string())
                .as_deref()
                == Some(self.owner.as_str());
            if ours {
                let _ = table.remove(self.path.as_str());
            }
        }
        let _ = txn.commit();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn debug_open_real_db() {
        let db = std::env::var("MIRACH_DEBUG_DB").unwrap_or_else(|_| "E:/.store.redb".into());
        match RedbFs::open(&db, "G:/") {
            Ok(fs) => {
                let keys = fs.list_file_keys_sync().unwrap_or_default();
                eprintln!("OPEN OK keys={}", keys.len());
                if let Some(first) = keys.first() {
                    let rows = fs.entry_skeleton_sync(first).unwrap_or_default();
                    eprintln!(
                        "SKEL {:?} first={:?}",
                        rows.len(),
                        rows.first().map(|row| (
                            row.kind.as_str(),
                            row.id.as_deref(),
                            row.lane.as_deref()
                        ))
                    );
                }
            }
            Err(e) => eprintln!("OPEN ERR {e:?}"),
        }
    }

    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rpi-redb-fs-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn compacts_oversized_store_once() {
        let root = dir("compact");
        let p = root.join("big.redb");
        // Seed through the raw redb API so the file is > 64 MiB before the
        // first RedbFs::open (the shared registry caches instances per path).
        {
            let db = Database::create(&p).unwrap();
            let txn = db.begin_write().unwrap();
            {
                let mut table = txn
                    .open_table(redb::TableDefinition::<u64, &[u8]>::new("blob"))
                    .unwrap();
                table
                    .insert(1, vec![7u8; 70 * 1024 * 1024].as_slice())
                    .unwrap();
            }
            txn.commit().unwrap();
            // Drop the payload again: free pages stay in the file until compaction.
            let txn = db.begin_write().unwrap();
            {
                let mut table = txn
                    .open_table(redb::TableDefinition::<u64, &[u8]>::new("blob"))
                    .unwrap();
                table.remove(1).unwrap();
            }
            txn.commit().unwrap();
        }
        let before = std::fs::metadata(&p).unwrap().len();
        // 打开一次触发首启压缩；句柄本身不参与断言，保持在作用域内即可。
        let _fs = RedbFs::open(&p, &root).unwrap();
        let after = std::fs::metadata(&p).unwrap().len();
        assert!(
            after < before,
            "compaction did not shrink: {before} -> {after}"
        );
    }

    #[tokio::test]
    async fn roundtrip_write_append_rename_list_and_truncate() {
        let root = dir("roundtrip");
        let fs = RedbFs::open(root.join("sessions.redb"), &root).unwrap();
        let path = normalize(&root.join("s/--c--w--/a.jsonl"));
        fs.write_file(&path, FileContent::Text("a\n".into()), None)
            .await
            .unwrap();
        fs.append_file(&path, FileContent::Text("b\n".into()), None)
            .await
            .unwrap();
        assert_eq!(fs.read_text_file(&path, None).await.unwrap(), "a\nb\n");
        assert_eq!(
            fs.read_text_lines(&path, Some(1), None).await.unwrap(),
            vec!["a".to_string()]
        );
        let info = fs.file_info(&path, None).await.unwrap();
        assert_eq!(info.size, 4);
        assert_eq!(
            fs.list_dir(&normalize(&root.join("s/--c--w--")), None)
                .await
                .unwrap()
                .len(),
            1
        );
        fs.truncate_file(&path, 2, None).await.unwrap();
        assert_eq!(fs.read_text_file(&path, None).await.unwrap(), "a\n");
        let renamed = normalize(&root.join("s/--c--w--/b.jsonl"));
        fs.rename_file(&path, &renamed, None).await.unwrap();
        assert!(!fs.exists(&path, None).await.unwrap());
        assert!(fs.exists(&renamed, None).await.unwrap());
        assert!(
            fs.has_file_with_suffix(&normalize(&root.join("s/--c--w--")), ".jsonl", None)
                .await
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn writer_lease_is_exclusive_until_dropped() {
        let root = dir("lease");
        let fs = RedbFs::open(root.join("sessions.redb"), &root).unwrap();
        let path = normalize(&root.join("s/x.jsonl"));
        let lease = fs.try_acquire_writer_lease(&path).await.unwrap().unwrap();
        lease.verify_fence().unwrap();
        let second = fs.try_acquire_writer_lease(&path).await;
        assert!(second.is_err(), "second lease must fail closed");
        drop(lease);
        let third = fs.try_acquire_writer_lease(&path).await.unwrap();
        assert!(third.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn repro_create_append() {
        let root = dir("repro");
        let fs = RedbFs::open(root.join("r.redb"), &root).unwrap();
        let path = normalize(&root.join("s/h.jsonl"));
        fs.write_new_file(&path, FileContent::Bytes(Vec::new()), None)
            .await
            .unwrap();
        fs.append_file(
            &path,
            FileContent::Text(
                "{\"kind\":\"header\",\"version\":4}
"
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
        fs.append_file(
            &path,
            FileContent::Text(
                "{\"kind\":\"entry\",\"seq\":1}
"
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
        let text = fs.read_text_file(&path, None).await.unwrap();
        eprintln!("TEXT={text:?}");
        assert!(text.starts_with("{\"kind\":\"header\""));
    }

    #[tokio::test]
    async fn entries_segment_roundtrip_append_page_truncate_rename() {
        let root = dir("rows");
        let fs = RedbFs::open(root.join("rows.redb"), &root).unwrap();
        let path = normalize(&root.join("s/a.jsonl"));
        let header =
            "{\"kind\":\"header\",\"version\":4,\"id\":\"x\",\"createdAt\":1,\"cwd\":\"c\"}\n";
        let e1 = "{\"kind\":\"entry\",\"seq\":1,\"type\":\"message\",\"parentId\":\"p1\",\"timestamp\":1}\n";
        let e2 = "{\"kind\":\"entry\",\"seq\":2,\"type\":\"message\",\"timestamp\":2}\n";
        fs.write_file(&path, FileContent::Text(format!("{header}{e1}")), None)
            .await
            .unwrap();
        fs.append_file(&path, FileContent::Text(e2.to_string()), None)
            .await
            .unwrap();
        assert_eq!(
            fs.read_text_file(&path, None).await.unwrap(),
            format!("{header}{e1}{e2}")
        );

        let skeleton = fs.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 3);
        assert_eq!(skeleton[1].entry_type.as_deref(), Some("message"));
        assert_eq!(skeleton[1].parent_id.as_deref(), Some("p1"));
        let (page, next) = fs.entry_page_sync(&path, 0, 1).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(next, Some(1));
        let (page, next) = fs.entry_page_sync(&path, next.unwrap(), 10).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(next, None);

        let all = fs.read_text_file(&path, None).await.unwrap();
        assert_eq!(
            fs.read_bytes_prefix_sync(&path, 5).unwrap().unwrap(),
            &all.as_bytes()[..5]
        );
        let size = fs.file_meta_sync(&path).unwrap().unwrap().0;
        assert_eq!(
            fs.read_bytes_range_sync(&path, size - 5, 5)
                .unwrap()
                .unwrap(),
            &all.as_bytes()[all.len() - 5..]
        );

        fs.append_file(
            &path,
            FileContent::Text("{\"kind\":\"entry\",\"seq\":3".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            fs.entry_skeleton_sync(&path).unwrap().last().unwrap().kind,
            "partial"
        );
        fs.append_file(
            &path,
            FileContent::Text(",\"type\":\"message\",\"timestamp\":3}\n".into()),
            None,
        )
        .await
        .unwrap();
        let skeleton = fs.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 4);
        assert_eq!(skeleton[3].seq, Some(3));

        let cut = header.len() as u64 + 6;
        fs.truncate_file(&path, cut, None).await.unwrap();
        assert_eq!(
            fs.read_text_file(&path, None).await.unwrap(),
            format!("{header}{}", &e1[..6])
        );
        let skeleton = fs.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 2);
        assert_eq!(skeleton[1].kind, "partial");

        let tmp = normalize(&root.join("s/a.jsonl.tmp"));
        fs.rename_file(&path, &tmp, None).await.unwrap();
        assert_eq!(
            fs.read_text_file(&tmp, None).await.unwrap(),
            format!("{header}{}", &e1[..6])
        );
        fs.rename_file(&tmp, &path, None).await.unwrap();
        assert_eq!(fs.entry_skeleton_sync(&path).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v1 六字段 `entries` 表在 open 时迁到 `entries_v2`（解析出 id/lane），
    /// 旧表删除、骨架可用。
    #[tokio::test]
    async fn v1_entries_table_migrates_on_open() {
        let root = dir("v1migrate");
        let db_path = root.join("legacy.redb");
        let path = normalize(&root.join("s/v1.jsonl"));
        let fs = RedbFs::open(&db_path, &root).unwrap();
        let header = b"{\"kind\":\"header\",\"version\":4}\n";
        let entry = b"{\"kind\":\"entry\",\"seq\":1,\"type\":\"message\",\"id\":\"e1\",\"lane\":\"main\",\"timestamp\":1}\n";
        {
            let txn = fs.db().begin_write().unwrap();
            {
                let mut v1 = txn.open_table(ENTRIES_V1).unwrap();
                v1.insert(
                    &(path.as_str(), 0u64),
                    (0, "header", "", "", header.as_slice()),
                )
                .unwrap();
                v1.insert(
                    &(path.as_str(), 1u64),
                    (1, "entry", "message", "", entry.as_slice()),
                )
                .unwrap();
            }
            {
                let total = (header.len() + entry.len()) as u64;
                let mut files = txn.open_table(FILES).unwrap();
                files.insert(path.as_str(), (b"".as_slice(), 1)).unwrap();
                let mut sizes = txn.open_table(SIZES).unwrap();
                sizes.insert(path.as_str(), total).unwrap();
                txn.open_table(SEGMENTED)
                    .unwrap()
                    .insert(path.as_str(), ())
                    .unwrap();
            }
            txn.delete_table(ENTRIES).unwrap();
            txn.commit().unwrap();
        }
        // 同进程再 open 走迁移（共享 Database，但表已不在）。
        let reopened = RedbFs::open(&db_path, &root).unwrap();
        let skeleton = reopened.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 2);
        assert_eq!(skeleton[1].id.as_deref(), Some("e1"));
        assert_eq!(skeleton[1].lane.as_deref(), Some("main"));
        assert!(skeleton[1].kind == "entry");
        let read = reopened.db().begin_read().unwrap();
        assert!(read.open_table(ENTRIES_V1).is_err(), "old table removed");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 上一版 entry 行没有 id/lane/leaf：回填后骨架恢复元数据。
    #[tokio::test]
    async fn backfill_restores_entry_metadata() {
        let root = dir("backfill");
        let fs = RedbFs::open(root.join("bf.redb"), &root).unwrap();
        let path = normalize(&root.join("s/bf.jsonl"));
        let header = b"{\"kind\":\"header\",\"version\":4}\n";
        let entry = b"{\"kind\":\"entry\",\"seq\":1,\"type\":\"message\",\"id\":\"e1\",\"lane\":\"main\",\"timestamp\":1}\n";
        fs.write_file(&path, FileContent::Bytes(header.to_vec()), None)
            .await
            .unwrap();
        fs.append_file(&path, FileContent::Bytes(entry.to_vec()), None)
            .await
            .unwrap();
        // 抹掉元数据模拟上一版行。
        {
            let txn = fs.db().begin_write().unwrap();
            let mut table = txn.open_table(ENTRIES).unwrap();
            let rows: Vec<(
                u64,
                (u64, String, String, String, String, String, String, Vec<u8>),
            )> = {
                let mut out = Vec::new();
                for row in table
                    .range::<(&str, u64)>((path.as_str(), 0)..=(path.as_str(), u64::MAX))
                    .unwrap()
                {
                    let (k, v) = row.unwrap();
                    let v = v.value();
                    out.push((
                        k.value().1,
                        (
                            v.0,
                            v.1.to_string(),
                            v.2.to_string(),
                            v.3.to_string(),
                            String::new(),
                            String::new(),
                            String::new(),
                            v.7.to_vec(),
                        ),
                    ));
                }
                out
            };
            for (ord, (seq, kind, entry_type, parent_id, id, lane, leaf, bytes)) in rows {
                table
                    .insert(
                        &(path.as_str(), ord),
                        (
                            seq,
                            kind.as_str(),
                            entry_type.as_str(),
                            parent_id.as_str(),
                            id.as_str(),
                            lane.as_str(),
                            leaf.as_str(),
                            bytes.as_slice(),
                        ),
                    )
                    .unwrap();
            }
            drop(table);
            txn.commit().unwrap();
        }
        assert!(fs.entry_skeleton_sync(&path).unwrap()[1].id.is_none());
        fs.debug_backfill().unwrap();
        let row = &fs.entry_skeleton_sync(&path).unwrap()[1];
        assert_eq!(row.id.as_deref(), Some("e1"));
        assert_eq!(row.lane.as_deref(), Some("main"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 轻量打开句柄：长会话小范围读取只回该段，byte_len 如实。
    /// 打开的读句柄绑定打开时代际：替换后范围读报错（与 libsql 同约束）。
    #[tokio::test]
    async fn open_read_file_rejects_range_after_replacement() {
        let root = dir("range-generation");
        let fs = RedbFs::open(root.join("r.redb"), &root).unwrap();
        let path = normalize(&root.join("s/a.jsonl"));
        fs.write_file(&path, FileContent::Text("aaaa\n".into()), None)
            .await
            .unwrap();
        let reader = fs.open_read_file(&path).await.unwrap().unwrap();
        assert_eq!(reader.read_range(0, 2).await.unwrap(), b"aa");
        fs.write_file(&path, FileContent::Text("bbbbbb\n".into()), None)
            .await
            .unwrap();
        assert!(reader.read_range(0, 2).await.is_err());
        // read_all 也必须绑定代际（此前按路径直读，会返回替换后的字节）。
        assert!(reader.read_all().await.is_err());
    }
    /// 同上：redb 不能先复制全部行再切片。
    #[tokio::test]
    async fn early_small_range_only_hydrates_overlapping_rows() {
        let root = dir("range-bytes");
        let fs = RedbFs::open(root.join("b.redb"), &root).unwrap();
        let path = normalize(&root.join("s/long.jsonl"));
        let body: String = (0..400)
            .map(|i| {
                format!(
                    "{{\"kind\":\"entry\",\"seq\":{i},\"pad\":\"{}\"}}
",
                    "x".repeat(1100)
                )
            })
            .collect();
        fs.write_file(&path, FileContent::Text(body.clone()), None)
            .await
            .unwrap();
        let reader = fs.open_read_file(&path).await.unwrap().unwrap();
        let before = RANGE_BODY_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let got = reader.read_range(0, 32).await.unwrap();
        let hydrated = RANGE_BODY_BYTES.load(std::sync::atomic::Ordering::Relaxed) - before;
        assert_eq!(got, body.as_bytes()[..32].to_vec());
        assert!(
            hydrated < 64 * 1024,
            "hydrated {hydrated} bytes of {} for a 32-byte head read",
            body.len()
        );
    }
    /// 半行合并追加后，被合并行的偏移必须保持原起点（范围读不串位）。
    #[tokio::test]
    async fn range_read_after_partial_append_uses_merged_offset() {
        let root = dir("merge-offset");
        let fs = RedbFs::open(root.join("m.redb"), &root).unwrap();
        let path = normalize(&root.join("s/a.jsonl"));
        fs.write_file(
            &path,
            FileContent::Text(
                "first
aaaa"
                    .into(),
            ),
            None,
        )
        .await
        .unwrap();
        fs.append_file(
            &path,
            FileContent::Text(
                "bb
"
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
        let reader = fs.open_read_file(&path).await.unwrap().unwrap();
        assert_eq!(
            reader.read_range(10, 3).await.unwrap(),
            b"bb
"
        );
        assert_eq!(reader.read_range(0, 5).await.unwrap(), b"first");
    }
    /// rename 覆盖到已有过偏移索引的键：目标必须重建而不是沿用旧索引。
    #[tokio::test]
    async fn rename_invalidates_dest_offset_index() {
        let root = dir("rename-offset");
        let fs = RedbFs::open(root.join("r.redb"), &root).unwrap();
        let src = normalize(&root.join("s/a.jsonl"));
        let dest = normalize(&root.join("s/b.jsonl"));
        fs.write_file(
            &src,
            FileContent::Text(
                "one
two
"
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
        fs.write_file(
            &dest,
            FileContent::Text(
                "x
"
                .into(),
            ),
            None,
        )
        .await
        .unwrap();
        assert!(fs.open_read_file(&dest).await.unwrap().is_some()); // 建旧索引
        fs.remove(&dest, false, true, None).await.unwrap();
        fs.rename_file(&src, &dest, None).await.unwrap();
        let reader = fs.open_read_file(&dest).await.unwrap().unwrap();
        assert_eq!(reader.read_range(4, 3).await.unwrap(), b"two");
    }

    #[tokio::test]
    async fn open_read_file_reads_small_ranges() {
        let root = dir("range-reader");
        let fs = RedbFs::open(root.join("r.redb"), &root).unwrap();
        let path = normalize(&root.join("s/long.jsonl"));
        let body: String = (0..2000)
            .map(|i| format!("{{\"kind\":\"entry\",\"seq\":{i}}}\n"))
            .collect();
        fs.write_file(&path, FileContent::Text(body.clone()), None)
            .await
            .unwrap();
        let reader = fs.open_read_file(&path).await.unwrap().unwrap();
        assert_eq!(reader.byte_len().await.unwrap(), Some(body.len() as u64));
        let got = reader.read_range(100, 64).await.unwrap();
        assert_eq!(got, body.as_bytes()[100..164].to_vec());
        assert!(
            reader
                .read_range(body.len() as u64 + 5, 8)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// 旧版本写的整块 BLOB 会话：首次 append 必须无损转行表（升级路径）。
    #[tokio::test]
    async fn legacy_blob_session_converts_on_first_append() {
        let root = dir("legacy");
        let fs = RedbFs::open(root.join("legacy.redb"), &root).unwrap();
        let path = normalize(&root.join("s/old.jsonl"));
        let header = b"{\"kind\":\"header\"}\n";
        let txn = fs.db().begin_write().unwrap();
        {
            let mut table = txn.open_table(FILES).unwrap();
            table.insert(path.as_str(), (header.as_slice(), 1)).unwrap();
        }
        txn.commit().unwrap();
        fs.append_file(
            &path,
            FileContent::Text("{\"kind\":\"entry\",\"seq\":1}\n".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            fs.read_text_file(&path, None).await.unwrap(),
            "{\"kind\":\"header\"}\n{\"kind\":\"entry\",\"seq\":1}\n"
        );
        assert_eq!(fs.entry_skeleton_sync(&path).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
