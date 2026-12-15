//! Turso/libSQL backed [`FileSystem`] — the Turso sibling of
//! [`super::sql_fs`] (rusqlite) and [`super::redb_fs`].
//!
//! Same contract, same schema (`files(path, bytes, mtime)` WITHOUT ROWID,
//! `dirs`, `leases`), same WAL + `BEGIN IMMEDIATE` write transactions — the SQL
//! statements are identical to `sql_fs`, only the driver changes: **`libsql`**
//! (Turso's own library) instead of `rusqlite`. Local mode is used here; the
//! remote form is `libsql::Builder::new_remote(url, token)` — schema and every
//! statement stay unchanged, only `open` differs.
//!
//! ## sync / async 两副面孔
//!
//! `libsql`'s API is async while the host index code needs sync accessors and
//! the engine runs on asupersync (not tokio). Every private helper therefore
//! exists twice: `*_async` (awaited by the `FileSystem` methods, no blocking)
//! and a sync twin that wraps it in [`futures::executor::block_on`] for the
//! host-side sync surface. **async 面里绝不调用 sync 面**——否则在
//! `futures::executor::block_on` 内层再 block_on 会直接 panic（本项目实测）。
//!
//! The local driver completes without an executor, so no private runtime and no
//! reactor is required.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use crate::env::{AppendFile, FileContent, FileInfo, FileKind, FileSystem, ReadFile, WriterLease};
use crate::error::{FileError, FileErrorCode};
use crate::normalize;

pub const LEASE_TTL_MS: i64 = 10 * 60 * 1000;

/// 确保 libsql 抢在其它 SQLite（rusqlite/libsqlite3-sys 链接的同一份 C 库）
/// 之前把 SQLite 初始化成 SERIALIZED 模式。
///
/// libsql 的 `Database::new` 断言 `sqlite3_config(SQLITE_CONFIG_SERIALIZED)`
/// 返回 OK；一旦别的 sqlite 实现先初始化过，这个调用返回 MISUSE → 断言炸
/// （实机：宿主同时链接 rusqlite，进程晚一步就 abort）。**进程内所有 sqlite
/// 使用前必须先调这里**：宿主在 `main()` 最前面调，测试在开库前调。
pub fn ensure_initialized() -> Result<(), FileError> {
    static INIT: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        futures::executor::block_on(libsql::Builder::new_local(":memory:").build())
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .clone()
    .map_err(|e| FileError::new(FileErrorCode::Unknown, format!("libsql 初始化失败: {e}")))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn err(code: FileErrorCode, path: &str, message: impl Into<String>) -> FileError {
    FileError::new(code, message).with_path(path)
}

fn file_name_of(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// 同一个库文件进程内唯一的 (database, connection)：宿主与引擎各自 open 时
/// 复用它——两条独立连接并发读 libsql 本地库会踩（实测 SIGSEGV），单连接 +
/// 互斥才是安全形状。
struct SharedStore {
    #[allow(dead_code)]
    db: Arc<libsql::Database>,
    conn: futures::lock::Mutex<libsql::Connection>,
}

/// 测试探针：范围读实际物化的正文字节数（验证只取重叠行）。
pub(crate) static RANGE_BODY_BYTES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// libSQL-backed [`FileSystem`]. Cheap to clone (shares the one connection).
#[derive(Clone)]

pub struct TursoFs {
    shared: Arc<SharedStore>,
    cwd: PathBuf,
    counter: Arc<AtomicU64>,
    /// 单调 mtime：毫秒时间戳在同毫秒内多次写会相等，排序/新鲜度比较需要严格递增。
    last_mtime: Arc<AtomicI64>,
}

impl TursoFs {
    /// libsql 的 `Connection` 克隆共享同一底层连接且**非线程安全**（并发 query
    /// 会撞 C 层 → SIGSEGV，实测）。锁用 `futures::lock::Mutex`：它不绑定任何
    /// 执行器；`tokio::sync::Mutex` + `futures::executor::block_on` 在启动索引
    /// 高峰期实测会丢唤醒（连接锁永远不释放、线程全挂）。
    async fn conn(&self) -> futures::lock::MutexGuard<'_, libsql::Connection> {
        self.shared.conn.lock().await
    }

    /// 打开（或创建）本地 libSQL 库。`db_path` 与 `sql_fs` 同形。
    pub fn open(db_path: impl AsRef<Path>, cwd: impl Into<PathBuf>) -> Result<Self, FileError> {
        ensure_initialized()?;
        let db_path = db_path.as_ref();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &db_path.to_string_lossy(),
                    format!("turso fs: create db dir failed: {e}"),
                )
            })?;
        }
        // 同一库文件在进程内只开一个 `Database`（宿主与引擎各有自己的缓存，
        // 库里再开第二个实例在 libsql 下会互相踩 → 直接 SIGSEGV，实测）。
        // 键 = 规范化父目录 + 文件名（两边的根字符串斜杠可能不同），与 redb_fs 同法。
        let key = {
            let parent = db_path
                .parent()
                .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
                .unwrap_or_default();
            let name = db_path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            parent.join(name)
        };
        static SHARED: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<SharedStore>>>,
        > = std::sync::OnceLock::new();
        let shared = SHARED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let mut guard = shared.lock().map_err(|_| {
            err(
                FileErrorCode::Unknown,
                &db_path.to_string_lossy(),
                "turso fs: shared map poisoned",
            )
        })?;
        let store = if let Some(store) = guard.get(&key) {
            Arc::clone(store)
        } else {
            let db = Arc::new(
                futures::executor::block_on(libsql::Builder::new_local(&key).build()).map_err(
                    |e| {
                        err(
                            FileErrorCode::Unknown,
                            &db_path.to_string_lossy(),
                            format!("turso fs: open db failed: {e}"),
                        )
                    },
                )?,
            );
            let conn = db.connect().map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &db_path.to_string_lossy(),
                    format!("turso fs: connect failed: {e}"),
                )
            })?;
            let store = Arc::new(SharedStore {
                db,
                conn: futures::lock::Mutex::new(conn),
            });
            guard.insert(key, Arc::clone(&store));
            store
        };
        drop(guard);
        futures::executor::block_on(async {
            let conn = store.conn.lock().await;
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, bytes BLOB NOT NULL, mtime INTEGER NOT NULL, size INTEGER NOT NULL DEFAULT 0, segmented INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS dirs(path TEXT PRIMARY KEY) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS leases(path TEXT PRIMARY KEY, owner TEXT NOT NULL, expires INTEGER NOT NULL) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS entries(path TEXT NOT NULL, ord INTEGER NOT NULL, seq INTEGER, kind TEXT NOT NULL, entry_type TEXT, parent_id TEXT, id TEXT, lane TEXT, leaf_id TEXT, bytes BLOB NOT NULL, off INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(path, ord)) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;",
            )
            .await
        })
        .map_err(|e| err(FileErrorCode::Unknown, "", format!("turso fs: schema: {e}")))?;
        // 旧库迁移：早期 schema 没有 size/segmented 列（元数据曾要读整块 blob）。
        futures::executor::block_on(async {
            let conn = store.conn.lock().await;
            let mut rows = conn.query("PRAGMA table_info(files)", ()).await?;
            let mut has_size = false;
            let mut has_segmented = false;
            while let Some(row) = rows.next().await? {
                let name = row.get::<String>(1).unwrap_or_default();
                if name == "size" {
                    has_size = true;
                }
                if name == "segmented" {
                    has_segmented = true;
                }
            }
            drop(rows);
            if !has_size {
                conn.execute_batch(
                    "ALTER TABLE files ADD COLUMN size INTEGER NOT NULL DEFAULT 0;
                     UPDATE files SET size = length(bytes);",
                )
                .await?;
            }
            if !has_segmented {
                conn.execute_batch(
                    "ALTER TABLE files ADD COLUMN segmented INTEGER NOT NULL DEFAULT 0;",
                )
                .await?;
            }
            // entries 的骨架列（分支计数）：旧行补 NULL，读取方缺 id 就走回放。
            let mut rows = conn.query("PRAGMA table_info(entries)", ()).await?;
            let mut entry_columns = std::collections::HashSet::new();
            while let Some(row) = rows.next().await? {
                if let Ok(name) = row.get::<String>(1) {
                    entry_columns.insert(name);
                }
            }
            drop(rows);
            for column in ["id", "lane", "leaf_id"] {
                if !entry_columns.contains(column) {
                    conn.execute_batch(&format!("ALTER TABLE entries ADD COLUMN {column} TEXT;"))
                        .await?;
                }
            }

            if !entry_columns.contains("off") {
                conn.execute_batch("ALTER TABLE entries ADD COLUMN off INTEGER NOT NULL DEFAULT 0;")
                    .await?;
            }
            conn.execute_batch("CREATE INDEX IF NOT EXISTS entries_path_off ON entries(path, off);").await?;
            // 行字节偏移一次性回填（范围读按 off 直接定位重叠行）。标记后不再扫描。
            let offsets_done: Option<String> = {
                let mut rows = conn.query("SELECT value FROM meta WHERE key = 'entries_offsets_backfilled'", ()).await?;
                rows.next().await?.map(|row| row.get::<String>(0)).transpose()?
            };
            if offsets_done.is_none() {
                let mut paths: Vec<String> = Vec::new();
                let mut rows = conn.query("SELECT DISTINCT path FROM entries", ()).await?;
                while let Some(row) = rows.next().await? {
                    paths.push(row.get::<String>(0)?);
                }
                drop(rows);
                for path in paths {
                    let mut rows = conn
                        .query(
                            "SELECT ord, length(bytes) FROM entries WHERE path = ?1 ORDER BY ord",
                            libsql::params![&*path],
                        )
                        .await?;
                    let mut off = 0u64;
                    while let Some(row) = rows.next().await? {
                        let ord: i64 = row.get(0)?;
                        let len: i64 = row.get(1)?;
                        conn.execute(
                            "UPDATE entries SET off = ?3 WHERE path = ?1 AND ord = ?2",
                            libsql::params![&*path, ord, off as i64],
                        )
                        .await?;
                        off += len.max(0) as u64;
                    }
                }
                conn.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES('entries_offsets_backfilled', '1')",
                    (),
                )
                .await?;
            }
            // 一次性回填：上一版写入的 entry 行没有 id/lane/leaf_id 元数据。
            // 逐行从 payload 重抽，写入 schema_meta 标记后不再扫描；单条超过
            // 上限的行跳过（fast count 会因缺 id 回退回放）。
            let mut marker = conn
                .query("SELECT 1 FROM meta WHERE key = 'entries_backfilled'", ())
                .await?;
            let done = marker.next().await?.is_some();
            drop(marker);
            if !done {
                Self::backfill_entries_on(&conn).await?;
            }
            // 旧 BLOB 会话一次性转行表：冷库若来自分段化之前的库，skeleton
            // 读每篇都要整块取回再解析（列表启动期 × 多次刷新 = 分钟级）。
            let mut marker = conn
                .query("SELECT 1 FROM meta WHERE key = 'segments_migrated'", ())
                .await?;
            let done = marker.next().await?.is_some();
            drop(marker);
            if !done {
                Self::segment_legacy_files_on(&conn).await?;
            }
            Ok::<_, libsql::Error>(())
        })
        .map_err(|e| {
            err(
                FileErrorCode::Unknown,
                "",
                format!("turso fs: migrate: {e}"),
            )
        })?;
        // WAL 截断不在 open 里做：启动期多个根/线程同时 open 时，TRUNCATE
        // checkpoint 会把整条单连接锁按住（实测 45s 启动看门狗超时）。
        // 交给 SQLite 的 wal_autocheckpoint 自然回收。
        Ok(Self {
            shared: store,
            cwd: cwd.into(),
            counter: Arc::new(AtomicU64::new(0)),
            last_mtime: Arc::new(AtomicI64::new(0)),
        })
    }

    /// 回填旧 entry 行的 id/lane/leaf_id 并写标记（一次性；payload 单条超限
    /// 的行跳过，其会话读方会退回应放）。
    async fn backfill_entries_on(conn: &libsql::Connection) -> Result<(), libsql::Error> {
        let mut rows = conn
            .query("SELECT path, ord, bytes FROM entries WHERE id IS NULL", ())
            .await?;
        let mut updates: Vec<(String, i64, Option<String>, Option<String>, Option<String>)> =
            Vec::new();
        while let Some(row) = rows.next().await? {
            let path = row.get::<String>(0)?;
            let ord = row.get::<i64>(1)?;
            let bytes = row.get::<Vec<u8>>(2)?;
            let Ok(parsed) = crate::jsonl_segment::split_segment_lines(&bytes, &path) else {
                continue;
            };
            let Some(line) = parsed.into_iter().next() else {
                continue;
            };
            updates.push((
                path,
                ord,
                line.id.clone(),
                line.lane.clone(),
                line.leaf_id.clone(),
            ));
        }
        drop(rows);
        if !updates.is_empty() {
            conn.execute_batch("BEGIN IMMEDIATE").await?;
            for (path, ord, id, lane, leaf_id) in updates {
                conn.execute(
                    "UPDATE entries SET id = ?3, lane = ?4, leaf_id = ?5
                     WHERE path = ?1 AND ord = ?2",
                    libsql::params![path, ord, id, lane, leaf_id],
                )
                .await?;
            }
            conn.execute_batch("COMMIT").await?;
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('entries_backfilled', '1')",
            (),
        )
        .await?;
        Ok(())
    }

    /// 把库里遗留的整块 BLOB `.jsonl` 一次性转成行表并写 `segments_migrated`
    /// 标记。分段化之前建的库全靠这一步；单条超限的文件保持 BLOB（读方有
    /// 解析兜底）。
    async fn segment_legacy_files_on(conn: &libsql::Connection) -> Result<(), libsql::Error> {
        let mut rows = conn
            .query(
                "SELECT path, bytes FROM files WHERE segmented = 0 AND path LIKE '%.jsonl'",
                (),
            )
            .await?;
        let mut items: Vec<(String, Vec<u8>)> = Vec::new();
        while let Some(row) = rows.next().await? {
            items.push((row.get::<String>(0)?, row.get::<Vec<u8>>(1)?));
        }
        drop(rows);
        if items.is_empty() {
            conn.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES('segments_migrated', '1')",
                (),
            )
            .await?;
            return Ok(());
        }
        conn.execute_batch("BEGIN IMMEDIATE").await?;
        for (path, bytes) in items {
            let Ok(lines) = crate::jsonl_segment::split_segment_lines(&bytes, &path) else {
                continue;
            };
            conn.execute(
                "DELETE FROM entries WHERE path = ?1",
                libsql::params![path.as_str()],
            )
            .await?;
            for (ord, line) in lines.iter().enumerate() {
                conn.execute(
                    "INSERT INTO entries(path, ord, seq, kind, entry_type, parent_id, id, lane, leaf_id, bytes)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    libsql::params![
                        path.as_str(),
                        ord as i64,
                        line.seq.map(|seq| seq as i64),
                        line.kind,
                        line.entry_type.as_deref(),
                        line.parent_id.as_deref(),
                        line.id.as_deref(),
                        line.lane.as_deref(),
                        line.leaf_id.as_deref(),
                        line.bytes
                    ],
                )
                .await?;
            }
            conn.execute(
                "UPDATE files SET bytes = X'', segmented = 1 WHERE path = ?1",
                libsql::params![path.as_str()],
            )
            .await?;
        }
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('segments_migrated', '1')",
            (),
        )
        .await?;
        conn.execute_batch("COMMIT").await?;
        Ok(())
    }

    /// 强制重跑回填（测试用）。
    #[doc(hidden)]
    pub fn debug_backfill(&self) -> Result<(), FileError> {
        futures::executor::block_on(async {
            let conn = self.conn().await;
            Self::backfill_entries_on(&conn).await.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    "",
                    format!("turso fs: backfill: {e}"),
                )
            })
        })
    }

    // ── async 面（trait 方法用）─────────────────────────────────────────

    async fn read_file_async(&self, key: &str) -> Result<Option<(Vec<u8>, i64)>, FileError> {
        let conn = self.conn().await;
        Self::read_file_on(&conn, key).await
    }

    /// read_file_async 的持锁变体：调用方已持有连接锁时用（tokio Mutex 不可
    /// 重入，事务段里再 alias 加锁会死锁）。
    async fn read_file_on(
        conn: &libsql::Connection,
        key: &str,
    ) -> Result<Option<(Vec<u8>, i64)>, FileError> {
        let meta = Self::read_meta_full_async_on(conn, key).await?;
        let Some((size, mtime, segmented)) = meta else {
            return Ok(None);
        };
        if !segmented {
            let mut rows = conn
                .query(
                    "SELECT bytes FROM files WHERE path = ?1",
                    libsql::params![key],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: read: {e}")))?;
            return match rows
                .next()
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: read: {e}")))?
            {
                Some(row) => Ok(Some((
                    row.get::<Vec<u8>>(0).map_err(|e| {
                        err(FileErrorCode::Unknown, key, format!("turso fs: read: {e}"))
                    })?,
                    mtime,
                ))),
                None => Ok(None),
            };
        }
        let mut out = Vec::with_capacity(size as usize);
        let mut rows = conn
            .query(
                "SELECT bytes FROM entries WHERE path = ?1 ORDER BY ord",
                libsql::params![key],
            )
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: read entries: {e}"),
                )
            })?;
        while let Some(row) = rows.next().await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("turso fs: read entry: {e}"),
            )
        })? {
            out.extend_from_slice(&row.get::<Vec<u8>>(0).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: read entry: {e}"),
                )
            })?);
        }
        Ok(Some((out, mtime)))
    }

    /// 只读 (size, mtime)，不加载 blob。
    async fn read_meta_async(&self, key: &str) -> Result<Option<(u64, i64)>, FileError> {
        let conn = self.conn().await;
        Self::read_meta_async_on(&conn, key).await
    }

    async fn read_meta_async_on(
        conn: &libsql::Connection,
        key: &str,
    ) -> Result<Option<(u64, i64)>, FileError> {
        Ok(Self::read_meta_full_async_on(conn, key)
            .await?
            .map(|(size, mtime, _)| (size, mtime)))
    }

    /// 内部完整元数据：`(size, mtime, segmented)`。
    async fn read_meta_full_async_on(
        conn: &libsql::Connection,
        key: &str,
    ) -> Result<Option<(u64, i64, bool)>, FileError> {
        let mut rows = conn
            .query(
                "SELECT size, mtime, segmented FROM files WHERE path = ?1",
                libsql::params![key],
            )
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: meta: {e}")))?;
        match rows
            .next()
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: meta: {e}")))?
        {
            Some(row) => Ok(Some((
                row.get::<i64>(0)
                    .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: meta: {e}")))?
                    as u64,
                row.get::<i64>(1).map_err(|e| {
                    err(FileErrorCode::Unknown, key, format!("turso fs: meta: {e}"))
                })?,
                row.get::<i64>(2).map_err(|e| {
                    err(FileErrorCode::Unknown, key, format!("turso fs: meta: {e}"))
                })? != 0,
            ))),
            None => Ok(None),
        }
    }

    async fn is_dir_async(&self, key: &str) -> Result<bool, FileError> {
        let conn = self.conn().await;
        let mut rows = conn
            .query("SELECT 1 FROM dirs WHERE path = ?1", libsql::params![key])
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: dir: {e}")))?;
        Ok(rows
            .next()
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: dir: {e}")))?
            .is_some())
    }

    async fn write_bytes_async(&self, key: &str, bytes: &[u8]) -> Result<(), FileError> {
        crate::check_size(bytes.len() as u64, key)?;
        if !crate::jsonl_segment::is_segmented_key(key) {
            let conn = self.conn().await;
            conn.execute("DELETE FROM entries WHERE path = ?1", libsql::params![key])
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: write: {e}")))?;
            return conn
                .execute(
                    "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES(?1, ?2, ?3, ?4, 0)
                     ON CONFLICT(path) DO UPDATE SET bytes = excluded.bytes, mtime = excluded.mtime,
                     size = excluded.size, segmented = 0",
                    libsql::params![key, bytes, self.next_mtime(), bytes.len() as i64],
                )
                .await
                .map(|_| ())
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: write: {e}")));
        }
        let lines = crate::jsonl_segment::split_segment_lines(bytes, key)?;
        let conn = self.conn().await;
        conn.execute_batch("BEGIN IMMEDIATE")
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: begin: {e}")))?;
        let result: Result<(), FileError> = async {
            conn.execute("DELETE FROM entries WHERE path = ?1", libsql::params![key])
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: write: {e}")))?;
            let mut off = 0u64;
            for (ord, line) in lines.iter().enumerate() {
                Self::insert_entry_on(&conn, key, ord as i64, off, line).await?;
                off += line.bytes.len() as u64;
            }
            conn.execute(
                "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES(?1, X'', ?2, ?3, 1)
                 ON CONFLICT(path) DO UPDATE SET bytes = X'', mtime = excluded.mtime,
                 size = excluded.size, segmented = 1",
                libsql::params![key, self.next_mtime(), bytes.len() as i64],
            )
            .await
            .map(|_| ())
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: write: {e}")))
        }
        .await;
        match result {
            Ok(()) => conn.execute_batch("COMMIT").await.map(|_| ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: commit: {e}"),
                )
            }),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK").await;
                Err(e)
            }
        }
    }

    async fn insert_entry_on(
        conn: &libsql::Connection,
        key: &str,
        ord: i64,
        off: u64,
        line: &crate::jsonl_segment::SegmentLine<'_>,
    ) -> Result<(), FileError> {
        conn.execute(
            "INSERT INTO entries(path, ord, seq, kind, entry_type, parent_id, id, lane, leaf_id, bytes, off)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            libsql::params![
                key,
                ord,
                line.seq.map(|seq| seq as i64),
                line.kind,
                line.entry_type.as_deref(),
                line.parent_id.as_deref(),
                line.id.as_deref(),
                line.lane.as_deref(),
                line.leaf_id.as_deref(),
                line.bytes,
                off as i64
            ],
        )
        .await
        .map(|_| ())
        .map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("turso fs: write entry: {e}"),
            )
        })
    }

    /// 前缀读：段化文件按行覆盖，截断在 `max`；BLOB 走 SQL `substr`。
    async fn read_prefix_async(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, FileError> {
        let conn = self.conn().await;
        let Some((_, _, segmented)) = Self::read_meta_full_async_on(&conn, key).await? else {
            return Ok(None);
        };
        if !segmented {
            let mut rows = conn
                .query(
                    "SELECT substr(bytes, 1, ?2) FROM files WHERE path = ?1",
                    libsql::params![key, max as i64],
                )
                .await
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: read prefix: {e}"),
                    )
                })?;
            let _ = match rows.next().await.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: prefix row: {e}"),
                )
            })? {
                Some(row) => {
                    Ok::<Option<Vec<u8>>, FileError>(Some(row.get::<Vec<u8>>(0).map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            key,
                            format!("turso fs: read prefix: {e}"),
                        )
                    })?))
                }
                None => Ok(None),
            };
        }
        let mut out = Vec::with_capacity(max.min(64 * 1024));
        let mut rows = conn
            .query(
                "SELECT bytes FROM entries WHERE path = ?1 ORDER BY ord",
                libsql::params![key],
            )
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: read prefix: {e}"),
                )
            })?;
        while out.len() < max {
            let Some(row) = rows.next().await.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: prefix row: {e}"),
                )
            })?
            else {
                break;
            };
            let bytes = row.get::<Vec<u8>>(0).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: read prefix: {e}"),
                )
            })?;
            let take = (max - out.len()).min(bytes.len());
            out.extend_from_slice(&bytes[..take]);
        }
        Ok(Some(out))
    }

    /// 持锁区间读：调用方已持连接（事务内用）。
    async fn read_range_on(
        conn: &libsql::Connection,
        key: &str,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, FileError> {
        let Some((size, _, segmented)) = Self::read_meta_full_async_on(&conn, key).await? else {
            return Ok(None);
        };
        if !segmented {
            let mut rows = conn
                .query(
                    "SELECT substr(bytes, ?2, ?3) FROM files WHERE path = ?1",
                    libsql::params![key, offset as i64 + 1, len as i64],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}")))?;
            return match rows
                .next()
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}")))?
            {
                Some(row) => Ok(Some(row.get::<Vec<u8>>(0).map_err(|e| {
                    err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}"))
                })?)),
                None => Ok(None),
            };
        }
        let end = offset.saturating_add(len as u64).min(size);
        let mut chunks: Vec<(u64, Vec<u8>)> = Vec::new();
        // 偏移索引：只取与 [offset,end) 重叠的行，不再复制整段正文。
        let mut rows = conn
                .query(
                    "SELECT off, bytes FROM entries WHERE path = ?1 AND off < ?2 AND off + length(bytes) > ?3 ORDER BY off",
                    libsql::params![key, end as i64, offset as i64],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}")))?;
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}")))?
        {
            let start = row
                .get::<i64>(0)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}")))?
                as u64;
            let bytes = row
                .get::<Vec<u8>>(1)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: range: {e}")))?;
            RANGE_BODY_BYTES.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            chunks.push((start, bytes));
        }
        chunks.sort_by_key(|(start, _)| *start);
        let mut out = Vec::new();
        for (start, bytes) in chunks {
            let from = offset.saturating_sub(start) as usize;
            let to = (end.saturating_sub(start) as usize).min(bytes.len());
            if from < to {
                out.extend_from_slice(&bytes[from..to]);
            }
        }
        Ok(Some(out))
    }

    /// 区间读（摘要尾窗）：段化文件从尾部向前覆盖，只取重叠切片。
    pub fn read_range_sync(
        &self,
        key: &str,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, FileError> {
        futures::executor::block_on(async {
            let conn = self.conn().await;
            Self::read_range_on(&conn, key, offset, len).await
        })
    }

    async fn keys_with_prefix_async(&self, prefix: &str) -> Result<Vec<(String, i64)>, FileError> {
        // 前缀 → [prefix, prefix 上界)：走主键区间，不做全表 LIKE。
        let upper = crate::prefix_upper_bound(prefix);
        let conn = self.conn().await;
        let mut out = Vec::new();
        let mut rows = conn
            .query(
                "SELECT path, mtime FROM files WHERE path >= ?1 AND path < ?2",
                libsql::params![prefix, upper.as_str()],
            )
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    prefix,
                    format!("turso fs: keys: {e}"),
                )
            })?;
        while let Some(row) = rows.next().await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                prefix,
                format!("turso fs: key row: {e}"),
            )
        })? {
            out.push((
                row.get::<String>(0).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        prefix,
                        format!("turso fs: key: {e}"),
                    )
                })?,
                row.get::<i64>(1).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        prefix,
                        format!("turso fs: key: {e}"),
                    )
                })?,
            ));
        }
        let mut dirs = conn
            .query(
                "SELECT path FROM dirs WHERE path >= ?1 AND path < ?2",
                libsql::params![prefix, upper.as_str()],
            )
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    prefix,
                    format!("turso fs: dirs: {e}"),
                )
            })?;
        while let Some(row) = dirs.next().await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                prefix,
                format!("turso fs: dir row: {e}"),
            )
        })? {
            out.push((
                row.get::<String>(0).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        prefix,
                        format!("turso fs: dir: {e}"),
                    )
                })?,
                0,
            ));
        }
        Ok(out)
    }

    async fn list_keys_prefix_async(&self, prefix: &str) -> Result<Vec<String>, FileError> {
        let upper = crate::prefix_upper_bound(prefix);
        let conn = self.conn().await;
        let mut out = Vec::new();
        let mut rows = conn
            .query(
                "SELECT path FROM files WHERE path >= ?1 AND path < ?2",
                libsql::params![prefix, upper.as_str()],
            )
            .await
            .map_err(|e| err(FileErrorCode::Unknown, "", format!("turso fs: keys: {e}")))?;
        while let Some(row) = rows.next().await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                "",
                format!("turso fs: key row: {e}"),
            )
        })? {
            out.push(
                row.get::<String>(0)
                    .map_err(|e| err(FileErrorCode::Unknown, "", format!("turso fs: key: {e}")))?,
            );
        }
        out.sort();
        Ok(out)
    }

    async fn list_keys_async(&self) -> Result<Vec<String>, FileError> {
        let conn = self.conn().await;
        let mut out = Vec::new();
        let mut rows = conn
            .query("SELECT path FROM files", ())
            .await
            .map_err(|e| err(FileErrorCode::Unknown, "", format!("turso fs: keys: {e}")))?;
        while let Some(row) = rows.next().await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                "",
                format!("turso fs: key row: {e}"),
            )
        })? {
            out.push(
                row.get::<String>(0)
                    .map_err(|e| err(FileErrorCode::Unknown, "", format!("turso fs: key: {e}")))?,
            );
        }
        out.sort();
        Ok(out)
    }

    // ── sync 面（宿主索引；只有这里 block_on）──────────────────────────

    /// Sync read for host index code.
    pub fn read_bytes_sync(&self, key: &str) -> Result<Option<Vec<u8>>, FileError> {
        Ok(self.read_file_sync(key)?.map(|(bytes, _)| bytes))
    }

    /// Sync prefix read（宿主会话索引：只取首行 header）——SQL 侧 `substr`，
    /// 多 MB 的整块 blob 不离开 libSQL。
    pub fn read_bytes_prefix_sync(
        &self,
        key: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>, FileError> {
        futures::executor::block_on(self.read_prefix_async(key, max))
    }

    /// Sync 判断逻辑目录。
    pub fn is_dir_sync(&self, key: &str) -> Result<bool, FileError> {
        futures::executor::block_on(async {
            let conn = self.conn().await;
            let mut rows = conn
                .query("SELECT 1 FROM dirs WHERE path = ?1", libsql::params![key])
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: dir: {e}")))?;
            Ok(rows
                .next()
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: dir: {e}")))?
                .is_some())
        })
    }

    /// Sync 判断写者租约是否被持有且未过期。
    pub fn lease_held_sync(&self, key: &str, now_ms: i64) -> Result<bool, FileError> {
        futures::executor::block_on(async {
            let conn = self.conn().await;
            let mut rows = conn
                .query(
                    "SELECT expires FROM leases WHERE path = ?1",
                    libsql::params![key],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: lease: {e}")))?;
            let expires =
                match rows.next().await.map_err(|e| {
                    err(FileErrorCode::Unknown, key, format!("turso fs: lease: {e}"))
                })? {
                    Some(row) => Some(row.get::<i64>(0).map_err(|e| {
                        err(FileErrorCode::Unknown, key, format!("turso fs: lease: {e}"))
                    })?),
                    None => None,
                };
            Ok(expires.is_some_and(|expires| expires > now_ms))
        })
    }

    /// Sync 建目录（宿主写完库键后补上逻辑目录，list_dir 才看得见）。
    pub fn create_dir_sync(&self, key: &str) -> Result<(), FileError> {
        futures::executor::block_on(async {
            let conn = self.conn().await;
            conn.execute(
                "INSERT OR IGNORE INTO dirs(path) VALUES(?1)",
                libsql::params![key],
            )
            .await
            .map(|_| ())
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: mkdir: {e}")))
        })
    }

    /// Sync 区间读取（摘要尾窗）：段化文件按行覆盖，BLOB 走 SQL substr。
    pub fn read_bytes_range_sync(
        &self,
        key: &str,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>, FileError> {
        self.read_range_sync(key, offset, len)
    }

    /// 全部骨架行（不含 payload）：两阶段查询的第一阶段。
    ///
    /// 一次查询取（名称, 主分支 message 数）：名称 = 最后一条 name fact；
    /// 计数 = 从 main 最后事件回溯的分支消息数。**单次连接锁**，避免宿主
    /// 「skeleton + meta + prefix + range」四次进出（实测会互锁/极慢）。
    ///
    /// 返回 `(Some(None), n)` = 名称被显式清空；`(None, n)` = 从未命名。
    /// 事实读取：(名称, 主分支 message 数) 一次调用，全部走**非递归**查询。
    ///
    /// 计数在骨架（只读元数据 SELECT）上回溯，与 redb 版同一算法。**不要用
    /// 递归 CTE**：libSQL 本地驱动在并发下实测会死锁（8 线程压测可复现）。
    /// 名称取最近 16 条 fact（`ORDER BY ord DESC LIMIT 16`）里的最后一条
    /// name fact；fact 行极少，不需要 payload 扫描。
    pub async fn session_facts_async(
        &self,
        key: &str,
    ) -> Result<(Option<Option<String>>, u64), FileError> {
        let skeleton = self.entry_skeleton_async(key).await?;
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

        let conn = self.conn().await;
        let mut name: Option<Option<String>> = None;
        let mut rows = conn
            .query(
                "SELECT bytes FROM entries WHERE path = ?1 AND kind = 'fact'
                 ORDER BY ord DESC LIMIT 16",
                libsql::params![key],
            )
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: facts: {e}")))?;
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: facts: {e}")))?
        {
            let bytes = row
                .get::<Vec<u8>>(0)
                .map_err(|e| err(FileErrorCode::Unknown, key, format!("turso fs: facts: {e}")))?;
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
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

    /// 同步包装（宿主非 async 面用）。
    pub fn session_facts_sync(
        &self,
        key: &str,
    ) -> Result<(Option<Option<String>>, u64), FileError> {
        futures::executor::block_on(self.session_facts_async(key))
    }

    /// 直接走只读元数据的 SELECT（用 `length(bytes)` 代替 payload）。早前
    /// 实现复用 page 再丢 payload，等于整篇读一遍——索引/列表逐个会话调用
    /// 会把启动拖死。
    pub async fn entry_skeleton_async(
        &self,
        key: &str,
    ) -> Result<Vec<crate::jsonl_segment::EntryMetaRow>, FileError> {
        use crate::jsonl_segment::EntryMetaRow;
        let conn = self.conn().await;
        let Some((_, _, segmented)) = Self::read_meta_full_async_on(&conn, key).await? else {
            return Ok(Vec::new());
        };
        if !segmented {
            // 旧 BLOB 文件：只能整块解析（与分页路径同一兜底）。
            let Some((bytes, _)) = Self::read_file_on(&conn, key).await? else {
                return Ok(Vec::new());
            };
            return Ok(crate::jsonl_segment::split_segment_lines(&bytes, key)?
                .iter()
                .enumerate()
                .map(|(ord, line)| EntryMetaRow::from_line(ord as u64, line))
                .collect());
        }
        let mut rows = conn
            .query(
                "SELECT ord, seq, kind, entry_type, parent_id, id, lane, leaf_id, length(bytes)
                     FROM entries WHERE path = ?1 ORDER BY ord",
                libsql::params![key],
            )
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: skeleton: {e}"),
                )
            })?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                key,
                format!("turso fs: skeleton: {e}"),
            )
        })? {
            out.push(EntryMetaRow {
                ord: row.get::<i64>(0).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })? as u64,
                seq: row
                    .get::<Option<i64>>(1)
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            key,
                            format!("turso fs: skeleton: {e}"),
                        )
                    })?
                    .map(|seq| seq as u64),
                kind: row.get::<String>(2).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })?,
                entry_type: row.get::<Option<String>>(3).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })?,
                parent_id: row.get::<Option<String>>(4).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })?,
                id: row.get::<Option<String>>(5).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })?,
                lane: row.get::<Option<String>>(6).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })?,
                leaf_id: row.get::<Option<String>>(7).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })?,
                len: row.get::<i64>(8).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: skeleton: {e}"),
                    )
                })? as u64,
            });
        }
        Ok(out)
    }

    /// 同步包装（宿主非 async 面用）。
    pub fn entry_skeleton_sync(
        &self,
        key: &str,
    ) -> Result<Vec<crate::jsonl_segment::EntryMetaRow>, FileError> {
        futures::executor::block_on(self.entry_skeleton_async(key))
    }

    /// `ord` 游标分页：返回 `ord >= after_ord` 的最多 `limit` 行，以及下一页游标
    /// （`None` = 到底）。段化文件只读 `limit` 行 payload；BLOB 文件退化为整块
    /// 解析（旧库未段化的会话仍可用）。
    pub fn entry_page_sync(
        &self,
        key: &str,
        after_ord: u64,
        limit: usize,
    ) -> Result<(Vec<crate::jsonl_segment::EntryRow>, Option<u64>), FileError> {
        use crate::jsonl_segment::{EntryMetaRow, EntryRow};
        futures::executor::block_on(async {
            let conn = self.conn().await;
            let Some((_, _, segmented)) = Self::read_meta_full_async_on(&conn, key).await? else {
                return Ok((Vec::new(), None));
            };
            if !segmented {
                let Some((bytes, _)) = Self::read_file_on(&conn, key).await? else {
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
            let fetch = limit.saturating_add(1).min(i64::MAX as usize);
            let mut rows = conn
                .query(
                    "SELECT ord, seq, kind, entry_type, parent_id, id, lane, leaf_id, length(bytes), bytes
                     FROM entries WHERE path = ?1 AND ord >= ?2 ORDER BY ord LIMIT ?3",
                    libsql::params![key, after_ord as i64, fetch as i64],
                )
                .await
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        key,
                        format!("turso fs: entry page: {e}"),
                    )
                })?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().await.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    key,
                    format!("turso fs: entry page: {e}"),
                )
            })? {
                out.push(EntryRow {
                    meta: EntryMetaRow {
                        ord: row.get::<i64>(0).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })? as u64,
                        seq: row
                            .get::<Option<i64>>(1)
                            .map_err(|e| {
                                err(
                                    FileErrorCode::Unknown,
                                    key,
                                    format!("turso fs: entry page: {e}"),
                                )
                            })?
                            .map(|seq| seq as u64),
                        kind: row.get::<String>(2).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })?,
                        entry_type: row.get::<Option<String>>(3).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })?,
                        parent_id: row.get::<Option<String>>(4).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })?,
                        id: row.get::<Option<String>>(5).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })?,
                        lane: row.get::<Option<String>>(6).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })?,
                        leaf_id: row.get::<Option<String>>(7).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })?,
                        len: row.get::<i64>(8).map_err(|e| {
                            err(
                                FileErrorCode::Unknown,
                                key,
                                format!("turso fs: entry page: {e}"),
                            )
                        })? as u64,
                    },
                    bytes: row.get::<Vec<u8>>(9).map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            key,
                            format!("turso fs: entry page: {e}"),
                        )
                    })?,
                });
                if out.len() > limit {
                    break;
                }
            }
            let next = if out.len() > limit {
                out.truncate(limit);
                out.last().map(|row| row.meta.ord + 1)
            } else {
                None
            };
            Ok((out, next))
        })
    }

    /// Sync write (import/migration).
    pub fn write_bytes_sync(&self, key: &str, bytes: &[u8]) -> Result<(), FileError> {
        futures::executor::block_on(self.write_bytes_async(key, bytes))
    }

    /// Sync (size, mtime).
    pub fn file_meta_sync(&self, key: &str) -> Result<Option<(u64, i64)>, FileError> {
        futures::executor::block_on(self.read_meta_async(key))
    }

    /// Sync 前缀键列举（走主键区间）。
    pub fn list_file_keys_prefix_sync(&self, prefix: &str) -> Result<Vec<String>, FileError> {
        futures::executor::block_on(self.list_keys_prefix_async(prefix))
    }

    /// Sync file-key listing (host session index).
    pub fn list_file_keys_sync(&self) -> Result<Vec<String>, FileError> {
        futures::executor::block_on(self.list_keys_async())
    }

    /// 直接执行一条 SQL（测试用：造旧 schema 的 BLOB 行，验证升级转换）。
    #[doc(hidden)]
    pub fn debug_exec(&self, sql: &str) -> Result<(), FileError> {
        futures::executor::block_on(async {
            let conn = self.conn().await;
            conn.execute(sql, ()).await.map(|_| ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    "",
                    format!("turso fs: debug exec: {e}"),
                )
            })
        })
    }

    fn read_file_sync(&self, key: &str) -> Result<Option<(Vec<u8>, i64)>, FileError> {
        futures::executor::block_on(self.read_file_async(key))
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
}

#[async_trait]
impl FileSystem for TursoFs {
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
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<String, FileError> {
        let path = crate::fs_key(path);
        let (bytes, _) = self
            .read_file_async(&path)
            .await?
            .ok_or_else(|| err(FileErrorCode::Unknown, &path, "file not found"))?;
        String::from_utf8(bytes)
            .map_err(|e| err(FileErrorCode::Unknown, &path, format!("not utf-8: {e}")))
    }

    async fn read_text_lines(
        &self,
        path: &str,
        max_lines: Option<usize>,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<String>, FileError> {
        let text = self.read_text_file(path, cancel).await?;
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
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
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        let path = crate::fs_key(path);
        self.read_file_async(&path)
            .await?
            .map(|(bytes, _)| bytes)
            .ok_or_else(|| err(FileErrorCode::Unknown, &path, "file not found"))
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
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        content: FileContent,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.write_bytes_async(&path, content.as_bytes()).await
    }

    async fn write_new_file(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        content: FileContent,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        if self.read_file_async(&path).await?.is_some() || self.is_dir_async(&path).await? {
            return Err(err(FileErrorCode::Unknown, &path, "file already exists"));
        }
        self.write_bytes_async(&path, content.as_bytes()).await
    }

    async fn append_file(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        content: FileContent,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        let conn = self.conn().await;
        conn.execute_batch("BEGIN IMMEDIATE").await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("turso fs: begin: {e}"),
            )
        })?;
        // 事务覆盖全部早退路径：元数据 / 大小检查 / 旧 BLOB 转换出错也必须回滚，
        // 否则共享连接停在事务里，下一条会话写入报 "cannot start a transaction".
        macro_rules! tx_try {
            ($e:expr) => {
                match $e {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = conn.execute_batch("ROLLBACK").await;
                        return Err(error);
                    }
                }
            };
        }
        // 事务覆盖全部早退路径：元数据 / 大小检查 / 旧 BLOB 转换出错也必须回滚。
        let bytes = content.as_bytes();
        let meta = tx_try!(Self::read_meta_full_async_on(&conn, &path).await);
        let current = meta.map(|(size, _, _)| size).unwrap_or(0);
        tx_try!(crate::check_size(current + bytes.len() as u64, &path));
        // 非 `.jsonl` 键（暂存/杂项）或段化标记为 0 且后缀不是 .jsonl → BLOB 追加。
        let segmented = crate::jsonl_segment::is_segmented_key(&path)
            || meta.is_some_and(|(_, _, segmented)| segmented);
        if segmented && meta.is_some_and(|(_, _, segmented)| !segmented) {
            // 旧库的整块 BLOB 会话首次追加：一次性转成行表（此后不再整块重写）。
            let Some((blob, mtime)) = tx_try!(Self::read_file_on(&conn, &path).await) else {
                let _ = conn.execute_batch("ROLLBACK").await;
                return Ok(());
            };
            {
                let lines = tx_try!(crate::jsonl_segment::split_segment_lines(&blob, &path));
                let mut off = 0u64;
                for (ord, line) in lines.iter().enumerate() {
                    tx_try!(Self::insert_entry_on(&conn, &path, ord as i64, off, line).await);
                    off += line.bytes.len() as u64;
                }
                tx_try!(conn.execute(
                    "UPDATE files SET bytes = X'', segmented = 1, size = ?2, mtime = ?3 WHERE path = ?1",
                    libsql::params![&*path, blob.len() as i64, mtime],
                )
                .await
                .map_err(|e| {
                    err(FileErrorCode::Unknown, &path, format!("turso fs: append convert: {e}"))
                }));
            }
        }
        let result: Result<(), FileError> = async {
            if segmented {
                let last = {
                    let mut rows = conn
                        .query(
                            "SELECT ord, bytes FROM entries WHERE path = ?1 ORDER BY ord DESC LIMIT 1",
                            libsql::params![&*path],
                        )
                        .await
                        .map_err(|e| {
                            err(FileErrorCode::Unknown, &path, format!("turso fs: append: {e}"))
                        })?;
                    match rows.next().await.map_err(|e| {
                        err(FileErrorCode::Unknown, &path, format!("turso fs: append: {e}"))
                    })? {
                        Some(row) => Some((
                            row.get::<i64>(0).map_err(|e| {
                                err(FileErrorCode::Unknown, &path, format!("turso fs: append: {e}"))
                            })?,
                            row.get::<Vec<u8>>(1).map_err(|e| {
                                err(FileErrorCode::Unknown, &path, format!("turso fs: append: {e}"))
                            })?,
                        )),
                        None => None,
                    }
                };
                let mut next_ord = last.as_ref().map(|(ord, _)| *ord + 1).unwrap_or(0);
                let mut rest: &[u8] = bytes;
                if let Some((ord, last_bytes)) = last {
                    if !last_bytes.ends_with(b"\n") {
                        match bytes.iter().position(|byte| *byte == b'\n') {
                            Some(pos) => {
                                let mut merged = last_bytes;
                                merged.extend_from_slice(&bytes[..=pos]);
                                let line = crate::jsonl_segment::split_segment_lines(&merged, &path)?
                                    .into_iter()
                                    .next()
                                    .ok_or_else(|| {
                                        err(FileErrorCode::Unknown, &path, "merged entry vanished")
                                    })?;
                                conn.execute(
                                    "UPDATE entries SET seq = ?3, kind = ?4, entry_type = ?5,
                                     parent_id = ?6, bytes = ?7 WHERE path = ?1 AND ord = ?2",
                                    libsql::params![
                                        &*path,
                                        ord,
                                        line.seq.map(|seq| seq as i64),
                                        line.kind,
                                        line.entry_type.as_deref(),
                                        line.parent_id.as_deref(),
                                        line.bytes
                                    ],
                                )
                                .await
                                .map_err(|e| {
                                    err(
                                        FileErrorCode::Unknown,
                                        &path,
                                        format!("turso fs: append merge: {e}"),
                                    )
                                })?;
                                rest = &bytes[pos + 1..];
                            }
                            None => {
                                let mut merged = last_bytes;
                                merged.extend_from_slice(bytes);
                                conn.execute(
                                    "UPDATE entries SET bytes = ?3 WHERE path = ?1 AND ord = ?2",
                                    libsql::params![&*path, ord, merged],
                                )
                                .await
                                .map_err(|e| {
                                    err(
                                        FileErrorCode::Unknown,
                                        &path,
                                        format!("turso fs: append merge: {e}"),
                                    )
                                })?;
                                rest = &[];
                            }
                        }
                    }
                }
                let consumed_before = (bytes.len() - rest.len()) as u64;
                let mut line_off = current + consumed_before;
                for line in crate::jsonl_segment::split_segment_lines(rest, &path)? {
                    Self::insert_entry_on(&conn, &path, next_ord, line_off, &line).await?;
                    next_ord += 1;
                    line_off += line.bytes.len() as u64;
                }
                let changed = conn
                    .execute(
                        "UPDATE files SET size = size + ?2, mtime = ?3 WHERE path = ?1",
                        libsql::params![&*path, bytes.len() as i64, self.next_mtime()],
                    )
                    .await
                    .map_err(|e| {
                        err(FileErrorCode::Unknown, &path, format!("turso fs: append: {e}"))
                    })?;
                if changed == 0 {
                    conn.execute(
                        "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES(?1, X'', ?2, ?3, 1)",
                        libsql::params![&*path, self.next_mtime(), bytes.len() as i64],
                    )
                    .await
                    .map_err(|e| {
                        err(FileErrorCode::Unknown, &path, format!("turso fs: append insert: {e}"))
                    })?;
                }
                return Ok(());
            }
            // SQL 侧拼接：UPDATE 不把整块 blob 搬进 Rust 再搬回去。
            let changed = conn
                .execute(
                    "UPDATE files SET bytes = CAST(bytes || CAST(?2 AS BLOB) AS BLOB), size = size + ?3, mtime = ?4
                     WHERE path = ?1",
                    libsql::params![&*path, bytes, bytes.len() as i64, self.next_mtime()],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, &path, format!("turso fs: append: {e}")))?;
            if changed == 0 {
                conn.execute(
                    "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES(?1, ?2, ?3, ?4, 0)",
                    libsql::params![&*path, bytes, self.next_mtime(), bytes.len() as i64],
                )
                .await
                .map_err(|e| {
                    err(FileErrorCode::Unknown, &path, format!("turso fs: append insert: {e}"))
                })?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => conn.execute_batch("COMMIT").await.map(|_| ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: commit: {e}"),
                )
            }),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK").await;
                Err(e)
            }
        }
    }

    async fn try_acquire_writer_lease(
        &self,
        path: &str,
    ) -> Result<Option<Box<dyn WriterLease>>, FileError> {
        let conn = self.conn().await;
        let owner = format!("{}-{}", std::process::id(), now_ms());
        let expires = now_ms() + LEASE_TTL_MS;
        conn.execute_batch("BEGIN IMMEDIATE").await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("turso fs: begin: {e}"),
            )
        })?;
        let held = async {
            let mut rows = conn
                .query(
                    "SELECT expires FROM leases WHERE path = ?1",
                    libsql::params![&*path],
                )
                .await
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: lease get: {e}"),
                    )
                })?;
            let held: Option<i64> = match rows.next().await.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: lease get: {e}"),
                )
            })? {
                Some(row) => Some(row.get::<i64>(0).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: lease get: {e}"),
                    )
                })?),
                None => None,
            };
            Ok::<_, FileError>(held)
        }
        .await?;
        if held.is_some_and(|expires| expires > now_ms()) {
            let _ = conn.execute_batch("ROLLBACK").await;
            return Err(err(
                FileErrorCode::PermissionDenied,
                path,
                "writer lease is held by another owner",
            ));
        }
        conn
            .execute(
                "INSERT INTO leases(path, owner, expires) VALUES(?1, ?2, ?3)
                 ON CONFLICT(path) DO UPDATE SET owner = excluded.owner, expires = excluded.expires",
                libsql::params![&*path, owner.as_str(), expires],
            )
            .await
            .map_err(|e| err(FileErrorCode::Unknown, &path, format!("turso fs: lease set: {e}")))?;
        conn.execute_batch("COMMIT")
            .await
            .map(|_| ())
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: commit: {e}"),
                )
            })?;
        Ok(Some(Box::new(TursoLease {
            fs: self.clone(),
            path: path.to_string(),
            owner,
        })))
    }

    async fn sync_file(
        &self,
        _path: &str,
        _data_only: bool,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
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

    async fn open_read_file(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
    ) -> Result<Option<Arc<dyn ReadFile>>, FileError> {
        let path = crate::fs_key(path);
        // 轻量句柄：只取 size，read_range 再按需读条目页。
        let meta = self.read_meta_async(&path).await?;
        let len = meta.map(|(size, _)| size).unwrap_or(0);
        let generation = meta.map(|(_, mtime)| mtime);
        let fs: Arc<dyn FileSystem> = Arc::new(self.clone());
        Ok(Some(Arc::new(
            crate::env::RangeReader::new(fs, path, len).with_generation(generation),
        )))
    }

    async fn generation(&self, path: &str) -> Result<Option<i64>, FileError> {
        let key = crate::fs_key(path);
        Ok(self.read_meta_async(&key).await?.map(|(_, mtime)| mtime))
    }
    async fn read_all_checked(
        &self,
        path: &str,
        expected: Option<i64>,
    ) -> Result<Vec<u8>, FileError> {
        let key = crate::fs_key(path);
        let conn = self.conn().await;
        conn.execute_batch("BEGIN DEFERRED").await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &key,
                format!("turso fs: begin: {e}"),
            )
        })?;
        let result: Result<Vec<u8>, FileError> = async {
            let Some((_, mtime, _)) = Self::read_meta_full_async_on(&conn, &key).await? else {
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
            let Some((bytes, _)) = Self::read_file_on(&conn, &key).await? else {
                return Err(err(FileErrorCode::Unknown, &key, "file not found"));
            };
            Ok(bytes)
        }
        .await;
        let _ = conn.execute_batch("ROLLBACK").await;
        result
    }

    async fn read_range_checked(
        &self,
        path: &str,
        offset: u64,
        length: usize,
        expected: Option<i64>,
    ) -> Result<Vec<u8>, FileError> {
        let key = crate::fs_key(path);
        let conn = self.conn().await;
        conn.execute_batch("BEGIN DEFERRED").await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &key,
                format!("turso fs: begin: {e}"),
            )
        })?;
        let result: Result<Vec<u8>, FileError> = async {
            let Some((_, mtime, _)) = Self::read_meta_full_async_on(&conn, &key).await? else {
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
            Self::read_range_on(&conn, &key, offset, length)
                .await?
                .ok_or_else(|| err(FileErrorCode::Unknown, &key, "short range"))
        }
        .await;
        let _ = conn.execute_batch("ROLLBACK").await;
        result
    }

    async fn open_append_file(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
    ) -> Result<Option<Box<dyn AppendFile>>, FileError> {
        let path = crate::fs_key(path);
        Ok(Some(Box::new(TursoAppend {
            fs: self.clone(),
            path: path.to_string(),
        })))
    }

    async fn truncate_file(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        len: u64,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        let conn = self.conn().await;
        let meta = Self::read_meta_full_async_on(&conn, &path)
            .await?
            .ok_or_else(|| err(FileErrorCode::NotFound, &path, "file not found"))?;
        let (size, _, segmented) = meta;
        if len > size {
            return Err(err(
                FileErrorCode::Unknown,
                &path,
                "truncate would grow the file",
            ));
        }
        if !segmented {
            drop(conn);
            let (current, _) = self
                .read_file_async(&path)
                .await?
                .ok_or_else(|| err(FileErrorCode::Unknown, &path, "file not found"))?;
            return self
                .write_bytes_async(&path, &current[..len as usize])
                .await;
        }
        conn.execute_batch("BEGIN IMMEDIATE").await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("turso fs: begin: {e}"),
            )
        })?;
        let result: Result<(), FileError> = async {
            // 按行裁剪：整行在界内的保留，跨界行截断重写，其后的行删除。
            let mut covered = 0u64;
            let mut cut_ord: Option<i64> = Some(0);
            let mut rows = conn
                .query(
                    "SELECT ord, bytes FROM entries WHERE path = ?1 ORDER BY ord",
                    libsql::params![&*path],
                )
                .await
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: truncate: {e}"),
                    )
                })?;
            while covered < len {
                let Some(row) = rows.next().await.map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: truncate: {e}"),
                    )
                })?
                else {
                    break;
                };
                let ord = row.get::<i64>(0).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: truncate: {e}"),
                    )
                })?;
                let bytes = row.get::<Vec<u8>>(1).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: truncate: {e}"),
                    )
                })?;
                let room = (len - covered) as usize;
                if bytes.len() > room {
                    let line = crate::jsonl_segment::split_segment_lines(&bytes, &path)?
                        .into_iter()
                        .next()
                        .ok_or_else(|| err(FileErrorCode::Unknown, &path, "entry vanished"))?;
                    let kept = &line.bytes[..room];
                    // 截断后的半行按 partial 处理（元数据以最终字节为准重解析）。
                    let reparsed = crate::jsonl_segment::split_segment_lines(kept, &path)?
                        .into_iter()
                        .next()
                        .ok_or_else(|| err(FileErrorCode::Unknown, &path, "entry vanished"))?;
                    conn.execute(
                        "UPDATE entries SET seq = ?3, kind = ?4, entry_type = ?5,
                         parent_id = ?6, bytes = ?7 WHERE path = ?1 AND ord = ?2",
                        libsql::params![
                            &*path,
                            ord,
                            reparsed.seq.map(|seq| seq as i64),
                            reparsed.kind,
                            reparsed.entry_type,
                            reparsed.parent_id,
                            reparsed.bytes
                        ],
                    )
                    .await
                    .map_err(|e| {
                        err(
                            FileErrorCode::Unknown,
                            &path,
                            format!("turso fs: truncate: {e}"),
                        )
                    })?;
                    cut_ord = Some(ord + 1);
                    break;
                }
                covered += bytes.len() as u64;
                cut_ord = Some(ord + 1);
            }
            if let Some(cut) = cut_ord {
                conn.execute(
                    "DELETE FROM entries WHERE path = ?1 AND ord >= ?2",
                    libsql::params![&*path, cut],
                )
                .await
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &path,
                        format!("turso fs: truncate: {e}"),
                    )
                })?;
            }
            conn.execute(
                "UPDATE files SET size = ?2, mtime = ?3 WHERE path = ?1",
                libsql::params![&*path, len as i64, self.next_mtime()],
            )
            .await
            .map(|_| ())
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: truncate: {e}"),
                )
            })
        }
        .await;
        match result {
            Ok(()) => conn.execute_batch("COMMIT").await.map(|_| ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: commit: {e}"),
                )
            }),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK").await;
                Err(e)
            }
        }
    }

    async fn rename_file(
        &self,
        source: &str,
        dest: &str,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let source = crate::fs_key(source);
        let dest = crate::fs_key(dest);
        let conn = self.conn().await;
        conn.execute_batch("BEGIN IMMEDIATE").await.map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &source,
                format!("turso fs: begin: {e}"),
            )
        })?;
        let result: Result<(), FileError> = async {
            // 目标若已存在会被覆盖；跨后缀按目标后缀段化 / 反段化。
            let Some((_, mtime, source_segmented)) =
                Self::read_meta_full_async_on(&conn, &source).await?
            else {
                return Err(err(FileErrorCode::NotFound, &source, "file not found"));
            };
            let dest_segmented = crate::jsonl_segment::is_segmented_key(&dest);
            let mut blob: Option<Vec<u8>> = None;
            if !source_segmented && dest_segmented {
                blob = Some(
                    Self::read_file_on(&conn, &source)
                        .await?
                        .map(|(bytes, _)| bytes)
                        .ok_or_else(|| err(FileErrorCode::NotFound, &source, "file not found"))?,
                );
            } else if source_segmented && !dest_segmented {
                blob = Some(
                    Self::read_file_on(&conn, &source)
                        .await?
                        .map(|(bytes, _)| bytes)
                        .unwrap_or_default(),
                );
            }
            conn.execute("DELETE FROM files WHERE path = ?1", libsql::params![&*dest])
                .await
                .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: delete: {e}")))?;
            conn.execute("DELETE FROM entries WHERE path = ?1", libsql::params![&*dest])
                .await
                .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: delete: {e}")))?;
            if dest_segmented {
                if let Some(blob) = blob {
                    let lines = crate::jsonl_segment::split_segment_lines(&blob, &source)?;
                    let mut off = 0u64;
                    for (ord, line) in lines.iter().enumerate() {
                        Self::insert_entry_on(&conn, &dest, ord as i64, off, line).await?;
                        off += line.bytes.len() as u64;
                    }
                    conn.execute(
                        "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES(?1, X'', ?2, ?3, 1)",
                        libsql::params![&*dest, mtime, blob.len() as i64],
                    )
                    .await
                    .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: rename: {e}")))?;
                    conn.execute("DELETE FROM files WHERE path = ?1", libsql::params![&*source])
                        .await
                        .map_err(|e| {
                            err(FileErrorCode::Unknown, &source, format!("turso fs: delete: {e}"))
                        })?;
                } else {
                    conn.execute(
                        "UPDATE entries SET path = ?2 WHERE path = ?1",
                        libsql::params![&*source, &*dest],
                    )
                    .await
                    .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: rename: {e}")))?;
                    conn.execute(
                        "UPDATE files SET path = ?2 WHERE path = ?1",
                        libsql::params![&*source, &*dest],
                    )
                    .await
                    .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: rename: {e}")))?;
                }
            } else if let Some(blob) = blob {
                // 段化 → BLOB：物化后按普通文件写入。
                conn.execute("DELETE FROM entries WHERE path = ?1", libsql::params![&*source])
                    .await
                    .map_err(|e| {
                        err(FileErrorCode::Unknown, &source, format!("turso fs: delete: {e}"))
                    })?;
                let blob_len = blob.len() as i64;
                conn.execute(
                    "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES(?1, ?2, ?3, ?4, 0)",
                    libsql::params![&*dest, blob, mtime, blob_len],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: rename: {e}")))?;
                conn.execute("DELETE FROM files WHERE path = ?1", libsql::params![&*source])
                    .await
                    .map_err(|e| err(FileErrorCode::Unknown, &source, format!("turso fs: delete: {e}")))?;
            } else {
                conn.execute(
                    "UPDATE files SET path = ?2 WHERE path = ?1",
                    libsql::params![&*source, &*dest],
                )
                .await
                .map_err(|e| err(FileErrorCode::Unknown, &dest, format!("turso fs: rename: {e}")))?;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => conn.execute_batch("COMMIT").await.map(|_| ()).map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &source,
                    format!("turso fs: commit: {e}"),
                )
            }),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK").await;
                Err(e)
            }
        }
    }

    async fn file_info(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<FileInfo, FileError> {
        let path = crate::fs_key(path);
        if let Some((size, mtime)) = self.read_meta_async(&path).await? {
            return Ok(FileInfo {
                name: file_name_of(&path).to_string(),
                path: PathBuf::from(&path),
                kind: FileKind::File,
                size,
                mtime_ms: mtime,
            });
        }
        if self.is_dir_async(&path).await? {
            return Ok(FileInfo {
                name: file_name_of(&path).to_string(),
                path: PathBuf::from(&path),
                kind: FileKind::Directory,
                size: 0,
                mtime_ms: 0,
            });
        }
        Err(err(FileErrorCode::Unknown, &path, "path not found"))
    }

    async fn list_dir(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Vec<FileInfo>, FileError> {
        let path = crate::fs_key(path);
        let prefix = if path.ends_with('/') {
            path.to_string()
        } else {
            format!("{path}/")
        };
        let mut out = Vec::new();
        for (key, mtime) in self.keys_with_prefix_async(&prefix).await? {
            let rest = &key[prefix.len()..];
            if rest.is_empty() || rest.contains('/') {
                continue;
            }
            // keys_with_prefix 同时吐 dirs 行（mtime 0）：目录必须按 Directory
            // 上报，否则调用方的递归列举看不到子目录（与 redb 版对齐）。
            if self.is_dir_async(&key).await? {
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
                .read_meta_async(&key)
                .await?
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
        // 注意不能调 sync 面：调用方常已在外层 block_on 里（会嵌套执行器 panic）。
        self.list_keys_async().await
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
            .keys_with_prefix_async(&prefix)
            .await?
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
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<bool, FileError> {
        let path = crate::fs_key(path);
        Ok(self.read_meta_async(&path).await?.is_some() || self.is_dir_async(&path).await?)
    }

    async fn create_dir(
        &self,
        path: &str,
        recursive: bool,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        let paths = if recursive {
            crate::dir_prefixes(&path)
        } else {
            vec![path.clone()]
        };
        let conn = self.conn().await;
        for dir in paths {
            conn.execute(
                "INSERT OR IGNORE INTO dirs(path) VALUES(?1)",
                libsql::params![dir],
            )
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: mkdir: {e}"),
                )
            })?;
        }
        Ok(())
    }

    async fn remove(
        &self,
        path: &str,
        // 入参路径可能来自带反斜杠的根字符串：统一归一成键。
        _recursive: bool,
        _force: bool,
        _cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        let conn = self.conn().await;
        conn.execute("DELETE FROM files WHERE path = ?1", libsql::params![&*path])
            .await
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: remove: {e}"),
                )
            })?;
        conn.execute(
            "DELETE FROM entries WHERE path = ?1",
            libsql::params![&*path],
        )
        .await
        .map_err(|e| {
            err(
                FileErrorCode::Unknown,
                &path,
                format!("turso fs: remove: {e}"),
            )
        })?;
        conn.execute("DELETE FROM dirs WHERE path = ?1", libsql::params![&*path])
            .await
            .map(|_| ())
            .map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &path,
                    format!("turso fs: rmdir: {e}"),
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

pub struct TursoReader {
    bytes: Vec<u8>,
}

#[async_trait]
impl ReadFile for TursoReader {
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

struct TursoAppend {
    fs: TursoFs,
    path: String,
}

#[async_trait]
impl AppendFile for TursoAppend {
    async fn append(&mut self, bytes: &[u8]) -> Result<(), FileError> {
        self.fs
            .append_file(&self.path, FileContent::Bytes(bytes.to_vec()), None)
            .await
    }
}

struct TursoLease {
    fs: TursoFs,
    path: String,
    owner: String,
}

impl WriterLease for TursoLease {
    fn verify_fence(&self) -> Result<(), FileError> {
        let current = futures::executor::block_on(async {
            let conn = self.fs.conn().await;
            let mut rows = conn
                .query(
                    "SELECT owner FROM leases WHERE path = ?1",
                    libsql::params![self.path.as_str()],
                )
                .await
                .map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &self.path,
                        format!("turso fs: lease get: {e}"),
                    )
                })?;
            match rows.next().await.map_err(|e| {
                err(
                    FileErrorCode::Unknown,
                    &self.path,
                    format!("turso fs: lease get: {e}"),
                )
            })? {
                Some(row) => Ok::<_, FileError>(Some(row.get::<String>(0).map_err(|e| {
                    err(
                        FileErrorCode::Unknown,
                        &self.path,
                        format!("turso fs: lease get: {e}"),
                    )
                })?)),
                None => Ok::<_, FileError>(None),
            }
        })?;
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

impl Drop for TursoLease {
    fn drop(&mut self) {
        let _ = futures::executor::block_on(async {
            let conn = self.fs.conn().await;
            conn.execute(
                "DELETE FROM leases WHERE path = ?1 AND owner = ?2",
                libsql::params![self.path.as_str(), self.owner.as_str()],
            )
            .await
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rpi-turso-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run<F: std::future::Future>(fut: F) -> F::Output {
        futures::executor::block_on(fut)
    }

    /// sync 面（含 lease 的 verify_fence / Drop）不能在 `block_on` 内层调用
    /// ——内层 LocalPool 会 panic，所以每个 run 都是一次顶层 block_on。
    /// 跨线程使用同一个句柄（宿主命令跑在不同 worker 上）。
    #[test]
    fn turso_fs_crosses_threads() {
        let root = dir();
        let fs = TursoFs::open(root.join("t.db"), &root).unwrap();
        let path = normalize(&root.join("t/x.jsonl"));
        run(fs.write_file(
            &path,
            FileContent::Text(
                "x
"
                .into(),
            ),
            None,
        ))
        .unwrap();
        for _ in 0..40 {
            let fs2 = fs.clone();
            let path2 = path.clone();
            std::thread::spawn(move || {
                for _ in 0..30 {
                    let got = fs2.read_bytes_prefix_sync(&path2, 2).unwrap();
                    assert_eq!(
                        got.as_deref(),
                        Some(
                            b"x
"
                            .as_slice()
                        )
                    );
                    assert!(run(fs2.read_text_file(&path2, None)).is_ok());
                }
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(3000));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 追加失败（大小上限）后事务必须回滚：共享连接还能写另一条会话。
    #[test]
    fn append_overflow_rolls_back_transaction() {
        let root = std::env::temp_dir().join(format!("rpi-turso-overflow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let fs = TursoFs::open(root.join("t.db"), &root).unwrap();
        let oversized = normalize(&root.join("t/a.jsonl"));
        let other = normalize(&root.join("t/b.jsonl"));
        let big = "x".repeat(65 * 1024 * 1024);
        run(fs.append_file(&oversized, FileContent::Text(big), None)).unwrap_err();
        run(fs.append_file(&other, FileContent::Text("second\n".into()), None)).unwrap();
        let got = run(fs.read_text_file(&other, None)).unwrap();
        assert_eq!(got, "second\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn turso_fs_roundtrip_and_lease() {
        let root = dir();
        let fs = TursoFs::open(root.join("s.db"), &root).unwrap();
        let path = normalize(&root.join("s/x.jsonl"));
        run(fs.write_file(&path, FileContent::Text("a\n".into()), None)).unwrap();
        run(fs.append_file(&path, FileContent::Text("b\n".into()), None)).unwrap();
        assert_eq!(run(fs.read_text_file(&path, None)).unwrap(), "a\nb\n");
        let lease = run(fs.try_acquire_writer_lease(&path)).unwrap().unwrap();
        lease.verify_fence().unwrap();
        assert!(run(fs.try_acquire_writer_lease(&path)).is_err());
        assert!(run(fs.exists(&path, None)).unwrap());
        drop(lease);
        assert_eq!(
            fs.read_bytes_prefix_sync(&path, 2).unwrap().unwrap(),
            b"a\n"
        );
        assert_eq!(fs.list_file_keys_sync().unwrap().len(), 1);
        let dest = normalize(&root.join("s/y.jsonl"));
        run(fs.rename_file(&path, &dest, None)).unwrap();
        assert!(!run(fs.exists(&path, None)).unwrap());
        assert!(run(fs.exists(&dest, None)).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod size_tests {
    use super::*;

    fn run<F: std::future::Future>(fut: F) -> F::Output {
        futures::executor::block_on(fut)
    }

    fn dir() -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rpi-turso-size-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn meta_tracks_size_and_appends_concat_in_sql() {
        let root = dir();
        let fs = TursoFs::open(root.join("s.db"), &root).unwrap();
        let path = normalize(&root.join("s/x.jsonl"));
        futures::executor::block_on(fs.write_file(&path, FileContent::Text("a\n".into()), None))
            .unwrap();
        assert_eq!(fs.file_meta_sync(&path).unwrap().unwrap().0, 2);
        for _ in 0..3 {
            futures::executor::block_on(fs.append_file(
                &path,
                FileContent::Text("b\n".into()),
                None,
            ))
            .unwrap();
        }
        assert_eq!(fs.file_meta_sync(&path).unwrap().unwrap().0, 8);
        assert_eq!(
            futures::executor::block_on(fs.read_text_file(&path, None)).unwrap(),
            "a\nb\nb\nb\n"
        );
        // 前缀列举走区间，不误带别的前缀
        let sibling = normalize(&root.join("s/y.jsonl"));
        futures::executor::block_on(fs.write_file(&sibling, FileContent::Text("y".into()), None))
            .unwrap();
        let prefix = format!(
            "{}/",
            root.join("s")
                .to_string_lossy()
                .replace(char::from(92), "/")
        );
        assert_eq!(fs.list_file_keys_prefix_sync(&prefix).unwrap().len(), 2);
        // rename 搬行不改内容
        let dest = normalize(&root.join("s/z.jsonl"));
        futures::executor::block_on(fs.rename_file(&path, &dest, None)).unwrap();
        assert_eq!(fs.file_meta_sync(&dest).unwrap().unwrap().0, 8);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn entries_segment_roundtrip_append_page_truncate_rename() {
        let root = dir();
        let fs = TursoFs::open(root.join("rows.db"), &root).unwrap();
        let path = normalize(&root.join("s/a.jsonl"));
        let header =
            "{\"kind\":\"header\",\"version\":4,\"id\":\"x\",\"createdAt\":1,\"cwd\":\"c\"}\n";
        let e1 = "{\"kind\":\"entry\",\"seq\":1,\"type\":\"message\",\"parentId\":\"p1\",\"timestamp\":1}\n";
        let e2 = "{\"kind\":\"entry\",\"seq\":2,\"type\":\"message\",\"timestamp\":2}\n";
        run(fs.write_file(&path, FileContent::Text(format!("{header}{e1}")), None)).unwrap();
        run(fs.append_file(&path, FileContent::Text(e2.to_string()), None)).unwrap();
        assert_eq!(
            run(fs.read_text_file(&path, None)).unwrap(),
            format!("{header}{e1}{e2}")
        );

        let skeleton = fs.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 3);
        assert_eq!(skeleton[0].kind, "header");
        assert_eq!(skeleton[1].entry_type.as_deref(), Some("message"));
        assert_eq!(skeleton[1].parent_id.as_deref(), Some("p1"));
        // ord 游标分页：limit 之外给下一页游标。
        let (page, next) = fs.entry_page_sync(&path, 0, 1).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].meta.ord, 0);
        assert_eq!(next, Some(1));
        let (page, next) = fs.entry_page_sync(&path, next.unwrap(), 10).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(next, None);

        // 前缀 / 尾窗都不搬整块。
        let all = run(fs.read_text_file(&path, None)).unwrap();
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

        // 撕裂行：先追加半行，补齐后仍是同一行。
        run(fs.append_file(
            &path,
            FileContent::Text("{\"kind\":\"entry\",\"seq\":3".into()),
            None,
        ))
        .unwrap();
        assert_eq!(
            fs.entry_skeleton_sync(&path).unwrap().last().unwrap().kind,
            "partial"
        );
        run(fs.append_file(
            &path,
            FileContent::Text(",\"type\":\"message\",\"timestamp\":3}\n".into()),
            None,
        ))
        .unwrap();
        let skeleton = fs.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 4);
        assert_eq!(skeleton[3].seq, Some(3));
        assert_eq!(skeleton[3].kind, "entry");

        // 截断到行中：保留半行并按 partial 重打标。
        let cut = header.len() as u64 + 6;
        run(fs.truncate_file(&path, cut, None)).unwrap();
        assert_eq!(
            run(fs.read_text_file(&path, None)).unwrap(),
            format!("{header}{}", &e1[..6])
        );
        let skeleton = fs.entry_skeleton_sync(&path).unwrap();
        assert_eq!(skeleton.len(), 2);
        assert_eq!(skeleton[1].kind, "partial");

        // .jsonl → .tmp 物化反段化；再 rename 回 .jsonl 重新段化。
        let tmp = normalize(&root.join("s/a.jsonl.tmp"));
        run(fs.rename_file(&path, &tmp, None)).unwrap();
        assert_eq!(
            run(fs.read_text_file(&tmp, None)).unwrap(),
            format!("{header}{}", &e1[..6])
        );
        run(fs.rename_file(&tmp, &path, None)).unwrap();
        assert_eq!(fs.entry_skeleton_sync(&path).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn entry_over_limit_is_rejected() {
        let root = dir();
        let fs = TursoFs::open(root.join("limit.db"), &root).unwrap();
        let path = normalize(&root.join("s/big.jsonl"));
        let huge = format!(
            "{{\"kind\":\"entry\",\"seq\":1,\"pad\":\"{}\"}}\n",
            "x".repeat(16 * 1024 * 1024)
        );
        let error = run(fs.write_file(&path, FileContent::Text(huge), None)).unwrap_err();
        assert_eq!(error.code, crate::error::FileErrorCode::Invalid);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 上一版 entry 行没有 id/lane/leaf：回填后骨架恢复元数据。
    #[test]
    fn backfill_restores_entry_metadata() {
        let root = dir();
        let fs = TursoFs::open(root.join("bf.db"), &root).unwrap();
        let path = normalize(&root.join("s/bf.jsonl"));
        let header = "{\"kind\":\"header\",\"version\":4}\n";
        let entry = "{\"kind\":\"entry\",\"seq\":1,\"type\":\"message\",\"id\":\"e1\",\"lane\":\"main\",\"timestamp\":1}\n";
        run(fs.write_file(&path, FileContent::Text(format!("{header}{entry}")), None)).unwrap();
        fs.debug_exec("UPDATE entries SET id = NULL, lane = NULL, leaf_id = NULL")
            .unwrap();
        assert!(fs.entry_skeleton_sync(&path).unwrap()[1].id.is_none());
        fs.debug_backfill().unwrap();
        let row = &fs.entry_skeleton_sync(&path).unwrap()[1];
        assert_eq!(row.id.as_deref(), Some("e1"));
        assert_eq!(row.lane.as_deref(), Some("main"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧版本写的整块 BLOB 会话：首次 append 必须无损转行表（升级路径）。
    #[test]
    fn legacy_blob_session_converts_on_first_append() {
        let root = dir();
        let fs = TursoFs::open(root.join("legacy.db"), &root).unwrap();
        let path = normalize(&root.join("s/old.jsonl"));
        fs.debug_exec(&format!(
            "INSERT INTO files(path, bytes, mtime, size, segmented) VALUES('{path}', CAST('{{\"kind\":\"header\"}}\n' AS BLOB), 1, 18, 0)"
        ))
        .unwrap();
        run(fs.append_file(
            &path,
            FileContent::Text("{\"kind\":\"entry\",\"seq\":1}\n".into()),
            None,
        ))
        .unwrap();
        assert_eq!(
            run(fs.read_text_file(&path, None)).unwrap(),
            "{\"kind\":\"header\"}\n{\"kind\":\"entry\",\"seq\":1}\n"
        );
        assert_eq!(fs.entry_skeleton_sync(&path).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 打开的读句柄绑定打开时代际：文件被整体替换后范围读必须报错，
    /// 不能把新旧行错位拼进同一篇。
    #[tokio::test]
    async fn open_read_file_rejects_range_after_replacement() {
        let root = dir();
        let fs = TursoFs::open(root.join("r.db"), &root).unwrap();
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
        let _ = std::fs::remove_dir_all(&root);
    }
    /// 靠近文件头的短范围读只物化重叠行，不扫整段会话正文。
    #[tokio::test]
    async fn early_small_range_only_hydrates_overlapping_rows() {
        let root = dir();
        let fs = TursoFs::open(root.join("b.db"), &root).unwrap();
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
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧库（entries 无 off 列）open 必须迁移成功：建索引前先补列，
    /// 并按已有行字节数回填偏移（review 回归：索引曾在 ALTER 之前创建）。
    #[test]
    fn open_migrates_legacy_entries_without_off_column() {
        let root = dir();
        let db = root.join("legacy.db");
        run(async {
            let db = libsql::Builder::new_local(&db).build().await.unwrap();
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "CREATE TABLE entries(path TEXT NOT NULL, ord INTEGER NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(path, ord)) WITHOUT ROWID;",
            )
            .await
            .unwrap();
            for (ord, bytes) in [(0i64, b"aa".to_vec()), (1, b"bbb".to_vec())] {
                conn.execute(
                    "INSERT INTO entries(path, ord, bytes) VALUES('k', ?1, ?2)",
                    libsql::params![ord, bytes],
                )
                .await
                .unwrap();
            }
        });
        let fs = TursoFs::open(&db, &root).unwrap();
        let offsets = run(async {
            let conn = fs.conn().await;
            let mut rows = conn
                .query("SELECT ord, off FROM entries ORDER BY ord", ())
                .await
                .unwrap();
            let mut out = Vec::new();
            while let Some(row) = rows.next().await.unwrap() {
                out.push((row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()));
            }
            out
        });
        assert_eq!(offsets, vec![(0, 0), (1, 2)]);
        // 再次 open 幂等（索引/列已存在）。
        drop(fs);
        TursoFs::open(&db, &root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真实库探针：`MIRACH_DEBUG_COLD=<db>` 时打印键数与前 3 个键。
    #[test]
    fn debug_open_cold_db() {
        let path = std::env::var("MIRACH_DEBUG_COLD")
            .unwrap_or_else(|_| "C:/Users/Administrator/.rpi/sessions/.store.sqlite".into());
        let root = std::path::PathBuf::from(&path)
            .parent()
            .unwrap()
            .to_path_buf();
        let fs = TursoFs::open(&path, &root).unwrap();
        let keys = fs.list_file_keys_sync().unwrap();
        eprintln!("COLD OK keys={}", keys.len());
        for key in keys.iter().take(3) {
            println!("COLD KEY {key}");
        }
    }

    /// 实机探针：`MIRACH_DEBUG_FILE=<key>`，打印该键的 files/entries 统计。
    #[test]
    fn debug_file_stats() {
        let Ok(key) = std::env::var("MIRACH_DEBUG_FILE") else {
            return;
        };
        let db = std::env::var("MIRACH_DEBUG_COLD").unwrap();
        let root = std::path::PathBuf::from(&db)
            .parent()
            .unwrap()
            .to_path_buf();
        let fs = TursoFs::open(&db, &root).unwrap();
        futures::executor::block_on(async {
            let conn = fs.conn().await;
            let mut rows = conn
                .query(
                    "SELECT segmented, size, length(bytes) FROM files WHERE path = ?1",
                    libsql::params![key.as_str()],
                )
                .await
                .unwrap();
            while let Some(row) = rows.next().await.unwrap() {
                eprintln!(
                    "FILE seg={:?} size={:?} blob={:?}",
                    row.get::<i64>(0),
                    row.get::<i64>(1),
                    row.get::<i64>(2)
                );
            }
            drop(rows);
            let mut rows = conn
                .query(
                    "SELECT count(*), max(length(bytes)) FROM entries WHERE path = ?1",
                    libsql::params![key.as_str()],
                )
                .await
                .unwrap();
            while let Some(row) = rows.next().await.unwrap() {
                eprintln!(
                    "ENTRIES n={:?} max={:?}",
                    row.get::<i64>(0),
                    row.get::<i64>(1)
                );
            }
        });
    }

    #[test]
    fn debug_meta_keys() {
        let Ok(db) = std::env::var("MIRACH_DEBUG_COLD") else {
            return;
        };
        let root = std::path::PathBuf::from(&db)
            .parent()
            .unwrap()
            .to_path_buf();
        let fs = TursoFs::open(&db, &root).unwrap();
        futures::executor::block_on(async {
            let conn = fs.conn().await;
            let mut rows = conn.query("SELECT key FROM meta", ()).await.unwrap();
            while let Some(row) = rows.next().await.unwrap() {
                eprintln!("META {:?}", row.get::<String>(0));
            }
            drop(rows);
            let mut rows = conn
                .query(
                    "SELECT count(*) FROM files WHERE segmented = 0 AND path LIKE '%.jsonl'",
                    (),
                )
                .await
                .unwrap();
            while let Some(row) = rows.next().await.unwrap() {
                eprintln!("BLOBS {:?}", row.get::<i64>(0));
            }
        });
    }

    /// 压测：真实库副本上 8 线程 × 200 次 session_facts_sync / skeleton，
    /// 任何一次 20s 不返回即判定死锁并打印线程号。
    #[test]
    #[ignore]
    fn debug_stress_facts() {
        let Ok(src) = std::env::var("MIRACH_DEBUG_COLD") else {
            return;
        };
        let src = std::path::PathBuf::from(src);
        let root = std::env::temp_dir().join(format!("rpi-stress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("stress.sqlite");
        std::fs::copy(&src, &db).unwrap();
        // 也复制 wal 以保留最新数据（存在才拷）
        let _ = std::fs::copy(
            format!("{}-wal", src.display()),
            format!("{}-wal", db.display()),
        );
        let fs = std::sync::Arc::new(TursoFs::open(&db, &root).unwrap());
        let keys = fs.list_file_keys_sync().unwrap();
        assert!(!keys.is_empty());
        let mut handles = Vec::new();
        for t in 0..8 {
            let fs = fs.clone();
            let keys = keys.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..200 {
                    let key = &keys[(t * 37 + i) % keys.len()];
                    let started = std::time::Instant::now();
                    let mode = std::env::var("MIRACH_STRESS_MODE").unwrap_or_default();
                    let n = match mode.as_str() {
                        "meta" => fs
                            .file_meta_sync(key)
                            .map(|m| m.map(|(s, _)| s).unwrap_or(0))
                            .unwrap_or(0),
                        "skeleton" => fs
                            .entry_skeleton_sync(key)
                            .map(|r| r.len() as u64)
                            .unwrap_or(0),
                        _ => fs.session_facts_sync(key).map(|(_, n)| n).unwrap_or(0),
                    };
                    if started.elapsed() > std::time::Duration::from_secs(20) {
                        eprintln!("HANG thread={t} i={i} key={key} n={n}");
                        return;
                    }
                }
                eprintln!("DONE thread={t}");
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
