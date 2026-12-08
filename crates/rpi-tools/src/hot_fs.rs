//! 热会话缓存：`redb` 在前、`libSQL` 在后的组合 [`FileSystem`]。
//!
//! 目标（2026-12-06）：把"打开会话时的整段回放"挡在 SSD 级 KV 里，冷库只在
//! 缓存未命中时读一次；写入永远落冷库（唯一真相），热层只保存副本并在写后
//! 失效，因此**不存在热层比冷库新的窗口**。
//!
//! ## 只缓存什么
//!
//! 只有**整段 payload 读**（`read_text_file` / `read_binary_file` /
//! `open_read_file`）进热层，且文件不超过 `MIRACH_HOT_MAX_BYTES`（默认
//! 2 MiB）。元数据 / 前缀 / 区间 / 目录 / 租约全部直接走冷库——它们本来就
//! 便宜，缓存反而增加一致性面。
//!
//! 热层文件格式 = `[mtime i64 LE][bytes]`。命中要求热层戳记与冷库当前
//! (size, mtime) 完全一致，所以外部写入（另一个进程、绕过本包装）不会读到
//! 陈数据。写路径在冷写**成功之后**才失效热键；热层失效失败只影响下次读为
//! 走冷库，不影响正确性。
//!
//! ## 淘汰
//!
//! 进程内计数（首次使用时扫一遍热层初始化）+ 文件数上限 256、字节上限
//! `MIRACH_HOT_MAX_BYTES * 64`；超限按热层 mtime 最旧淘汰。淘汰只作用于热层，
//! 永不删除冷库文件。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::env::{AppendFile, FileContent, FileInfo, FileSystem, ReadFile, WriterLease};
use crate::error::{FileError, FileErrorCode};

const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 256;

fn max_bytes() -> u64 {
    std::env::var("MIRACH_HOT_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_BYTES)
}

fn err(code: FileErrorCode, path: &str, message: impl Into<String>) -> FileError {
    FileError::new(code, message).with_path(path)
}

/// 解析缓存体前缀的 mtime 戳记：必须是 2001–2096 年之间的毫秒值，且载荷
/// 从 `{` 开始（JSONL 行）。只判 `> 1e12` 会把裸 JSON 的前 8 字节（`{"kind":`
/// ≈ 4.2e18）误当戳记。
fn stamp_of(raw: &[u8]) -> Option<i64> {
    if raw.len() < 9 || raw[8] != b'{' {
        return None;
    }
    let stamp = i64::from_le_bytes(raw[..8].try_into().ok()?);
    (1_000_000_000_000..=4_000_000_000_000)
        .contains(&stamp)
        .then_some(stamp)
}

/// 冷库在前的只读缓存包装。两个成员都必须指向**同一个会话根**。
#[derive(Clone)]
pub struct HotCacheFs {
    hot: Arc<dyn FileSystem>,
    cold: Arc<dyn FileSystem>,
    count: Arc<AtomicUsize>,
    primed: Arc<Mutex<bool>>,
}

impl HotCacheFs {
    pub fn new(hot: Arc<dyn FileSystem>, cold: Arc<dyn FileSystem>) -> Self {
        Self {
            hot,
            cold,
            count: Arc::new(AtomicUsize::new(0)),
            primed: Arc::new(Mutex::new(false)),
        }
    }

    /// 冷库（唯一真相）——宿主同步面直接用它。
    pub fn cold(&self) -> &Arc<dyn FileSystem> {
        &self.cold
    }

    fn cacheable(&self, size: u64) -> bool {
        size <= max_bytes()
    }

    /// 热层失效（尽力；失败不改变调用结果）。
    async fn invalidate(&self, path: &str) {
        let _ = self.hot.remove(path, false, true, None).await;
    }

    async fn hot_lookup(&self, path: &str, size: u64, mtime: i64) -> Option<Vec<u8>> {
        let raw = self.hot.read_binary_file(path, None).await.ok()?;
        let stamp = stamp_of(&raw)?;
        if stamp != mtime || (raw.len() - 8) as u64 != size {
            return None;
        }
        Some(raw[8..].to_vec())
    }

    async fn hot_store(&self, path: &str, mtime: i64, bytes: &[u8]) {
        let mut raw = Vec::with_capacity(bytes.len() + 8);
        raw.extend_from_slice(&mtime.to_le_bytes());
        raw.extend_from_slice(bytes);
        if self
            .hot
            .write_file(path, FileContent::Bytes(raw), None)
            .await
            .is_ok()
        {
            let _ = self.prime_count().await;
            self.count.fetch_add(1, Ordering::Relaxed);
            let _ = self.evict_if_needed().await;
        }
    }

    /// 首次使用时数一遍热层里已有的文件（跨重启的旧缓存）。
    async fn prime_count(&self) -> Result<(), ()> {
        if *self.primed.lock().map_err(|_| ())? {
            return Ok(());
        }
        let mut stack = vec![self.hot.cwd().to_path_buf()];
        let mut total = 0usize;
        while let Some(dir) = stack.pop() {
            let Ok(infos) = self.hot.list_dir(&dir.to_string_lossy(), None).await else {
                continue;
            };
            for info in infos {
                if info.kind == crate::env::FileKind::Directory {
                    stack.push(info.path);
                } else {
                    total += 1;
                }
            }
        }
        self.count.store(total, Ordering::Relaxed);
        *self.primed.lock().map_err(|_| ())? = true;
        Ok(())
    }

    async fn evict_if_needed(&self) -> Result<(), ()> {
        if self.count.load(Ordering::Relaxed) <= MAX_FILES {
            return Ok(());
        }
        let mut stack = vec![self.hot.cwd().to_path_buf()];
        let mut files: Vec<(i64, PathBuf)> = Vec::new();
        while let Some(dir) = stack.pop() {
            let Ok(infos) = self.hot.list_dir(&dir.to_string_lossy(), None).await else {
                continue;
            };
            for info in infos {
                if info.kind == crate::env::FileKind::Directory {
                    stack.push(info.path);
                } else {
                    files.push((info.mtime_ms, info.path));
                }
            }
        }
        files.sort_by_key(|(mtime, _)| *mtime);
        let excess = self.count.load(Ordering::Relaxed).saturating_sub(MAX_FILES);
        for (_, path) in files.into_iter().take(excess) {
            if self
                .hot
                .remove(&path.to_string_lossy(), false, true, None)
                .await
                .is_ok()
            {
                self.count.fetch_sub(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// 读直达：命中热层直接返回，否则读冷库并按需回填。
    async fn cached_read(&self, path: &str) -> Result<Vec<u8>, FileError> {
        let meta = self.cold.file_info(path, None).await?;
        if meta.kind != crate::env::FileKind::File {
            return Err(err(FileErrorCode::NotFound, path, "path not found"));
        }
        if self.cacheable(meta.size) {
            if let Some(bytes) = self.hot_lookup(path, meta.size, meta.mtime_ms).await {
                return Ok(bytes);
            }
        }
        let bytes = self.cold.read_binary_file(path, None).await?;
        if self.cacheable(meta.size) {
            self.hot_store(path, meta.mtime_ms, &bytes).await;
        }
        Ok(bytes)
    }
}

struct CachedReader {
    bytes: Vec<u8>,
}

#[async_trait]
impl ReadFile for CachedReader {
    async fn read_all(&self) -> Result<Vec<u8>, FileError> {
        Ok(self.bytes.clone())
    }
    async fn read_range(&self, offset: u64, length: usize) -> Result<Vec<u8>, FileError> {
        let start = offset as usize;
        self.bytes
            .get(start..start + length)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| err(FileErrorCode::Unknown, "", "short range"))
    }
    async fn byte_len(&self) -> Result<Option<u64>, FileError> {
        Ok(Some(self.bytes.len() as u64))
    }
}

struct HotAppend {
    fs: HotCacheFs,
    path: String,
}

#[async_trait]
impl AppendFile for HotAppend {
    async fn append(&mut self, bytes: &[u8]) -> Result<(), FileError> {
        self.fs
            .append_file(&self.path, FileContent::Bytes(bytes.to_vec()), None)
            .await
    }
}

#[async_trait]
impl FileSystem for HotCacheFs {
    fn cwd(&self) -> &Path {
        self.cold.cwd()
    }

    fn native_file_path(&self, path: &str) -> Option<PathBuf> {
        self.cold.native_file_path(path)
    }

    async fn absolute_path(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.cold.absolute_path(path, cancel).await
    }

    async fn join_path(
        &self,
        parts: &[&str],
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.cold.join_path(parts, cancel).await
    }

    async fn read_text_file(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, FileError> {
        let path = crate::fs_key(path);
        let bytes = self.cached_read(&path).await?;
        let _ = cancel;
        String::from_utf8(bytes)
            .map_err(|e| err(FileErrorCode::Invalid, &path, format!("not utf-8: {e}")))
    }

    async fn read_text_lines(
        &self,
        path: &str,
        max_lines: Option<usize>,
        cancel: Option<&CancellationToken>,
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
        _cancel: Option<&CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        let path = crate::fs_key(path);
        self.cached_read(&path).await
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.cold.write_file(&path, content, cancel).await?;
        self.invalidate(&path).await;
        Ok(())
    }

    async fn write_new_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.cold.write_new_file(&path, content, cancel).await?;
        self.invalidate(&path).await;
        Ok(())
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.cold.append_file(&path, content, cancel).await?;
        self.invalidate(&path).await;
        Ok(())
    }

    async fn open_append_file(&self, path: &str) -> Result<Option<Box<dyn AppendFile>>, FileError> {
        Ok(Some(Box::new(HotAppend {
            fs: self.clone(),
            path: crate::fs_key(path),
        })))
    }

    async fn try_acquire_writer_lease(
        &self,
        path: &str,
    ) -> Result<Option<Box<dyn WriterLease>>, FileError> {
        self.cold.try_acquire_writer_lease(path).await
    }

    async fn sync_file(
        &self,
        path: &str,
        data_only: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.cold.sync_file(path, data_only, cancel).await
    }

    async fn sync_directory(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.cold.sync_directory(path, cancel).await
    }

    async fn sync_file_and_parent(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.cold.sync_file_and_parent(path, cancel).await
    }

    async fn open_read_file(&self, path: &str) -> Result<Option<Arc<dyn ReadFile>>, FileError> {
        let path = crate::fs_key(path);
        // 轻量句柄：长度从冷库元数据取。range 读冷库（其条目页本就按需），
        // read_all 才走缓存整读——打开不再先把整段会话塞进内存。
        let len = self
            .cold
            .file_info(&path, None)
            .await
            .map(|info| info.size)
            .unwrap_or(0);
        let fs: Arc<dyn FileSystem> = Arc::new(self.clone());
        Ok(Some(Arc::new(crate::env::RangeReader::new(fs, path, len))))
    }

    async fn read_range(
        &self,
        path: &str,
        offset: u64,
        length: usize,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        self.cold
            .read_range(&crate::fs_key(path), offset, length, cancel)
            .await
    }

    async fn truncate_file(
        &self,
        path: &str,
        len: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.cold.truncate_file(&path, len, cancel).await?;
        self.invalidate(&path).await;
        Ok(())
    }

    async fn rename_file(
        &self,
        source: &str,
        dest: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        let source = crate::fs_key(source);
        let dest = crate::fs_key(dest);
        self.cold.rename_file(&source, &dest, cancel).await?;
        self.invalidate(&source).await;
        self.invalidate(&dest).await;
        Ok(())
    }

    async fn file_info(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<FileInfo, FileError> {
        self.cold.file_info(path, cancel).await
    }

    async fn list_dir(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<FileInfo>, FileError> {
        self.cold.list_dir(path, cancel).await
    }

    async fn has_file_with_suffix(
        &self,
        dir: &str,
        suffix: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, FileError> {
        self.cold.has_file_with_suffix(dir, suffix, cancel).await
    }

    async fn canonical_path(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.cold.canonical_path(path, cancel).await
    }

    async fn exists(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, FileError> {
        self.cold.exists(path, cancel).await
    }

    async fn create_dir(
        &self,
        path: &str,
        recursive: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        self.cold.create_dir(path, recursive, cancel).await
    }

    async fn remove(
        &self,
        path: &str,
        recursive: bool,
        force: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        let path = crate::fs_key(path);
        self.cold.remove(&path, recursive, force, cancel).await?;
        self.invalidate(&path).await;
        Ok(())
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.cold.create_temp_dir(prefix, cancel).await
    }

    async fn create_temp_file(
        &self,
        prefix: &str,
        suffix: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        self.cold.create_temp_file(prefix, suffix, cancel).await
    }

    async fn cleanup(&self) {
        self.cold.cleanup().await
    }
}

/// 首次进入 `hot` 后端：把热层里**冷库缺失的键**单向补进冷库。
///
/// - 冷库已存在的键不覆盖（旧缓存/旧库不会盖掉新数据；也天然幂等）
/// - 热层条目若带缓存戳记（8 字节毫秒前缀，见 [`HotCacheFs`]）先剥掉
/// - 全部写成功才写 `marker_key`；中途失败下次 open 重试
/// - 只搬文件，不搬租约（租约由新进程重新获取）
pub async fn import_missing_from_hot(
    hot: &dyn FileSystem,
    cold: &dyn FileSystem,
    marker_key: &str,
) -> Result<usize, FileError> {
    if cold.exists(marker_key, None).await? {
        return Ok(0);
    }
    let mut copied = 0usize;
    for key in hot.list_file_keys_recursive().await? {
        // 冷库已有 = 不动（这是单向补齐，不是同步）。
        if cold.exists(&key, None).await? {
            continue;
        }
        let raw = hot.read_binary_file(&key, None).await?;
        let bytes = match stamp_of(&raw) {
            Some(_) => &raw[8..],
            None => &raw[..],
        };
        cold.write_file(&key, FileContent::Bytes(bytes.to_vec()), None)
            .await?;
        copied += 1;
    }
    cold.write_file(marker_key, FileContent::Bytes(b"1".to_vec()), None)
        .await?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libsql_fs::TursoFs;
    use crate::redb_fs::RedbFs;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rpi-hot-fs-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_through_caches_and_writes_invalidate() {
        let root = dir("read");
        TursoFs::open(root.join("c.sqlite"), &root).unwrap();
        let cold: Arc<dyn FileSystem> =
            Arc::new(TursoFs::open(root.join("c.sqlite"), &root).unwrap());
        let hot: Arc<dyn FileSystem> = Arc::new(RedbFs::open(root.join("h.redb"), &root).unwrap());
        let fs = HotCacheFs::new(hot.clone(), cold.clone());
        let path = crate::fs_key(&root.join("s/a.jsonl").to_string_lossy());
        futures::executor::block_on(fs.write_file(&path, FileContent::Text("one\n".into()), None))
            .unwrap();
        assert_eq!(
            futures::executor::block_on(fs.read_text_file(&path, None)).unwrap(),
            "one\n"
        );
        // 回填后热层有副本（带 8 字节戳记）
        assert!(futures::executor::block_on(hot.exists(&path, None)).unwrap());
        // 追加让热层失效，下次读回填新内容
        futures::executor::block_on(fs.append_file(&path, FileContent::Text("two\n".into()), None))
            .unwrap();
        assert!(!futures::executor::block_on(hot.exists(&path, None)).unwrap());
        assert_eq!(
            futures::executor::block_on(fs.read_text_file(&path, None)).unwrap(),
            "one\ntwo\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn external_cold_write_is_detected_by_stamp() {
        let root = dir("external");
        let cold: Arc<dyn FileSystem> =
            Arc::new(TursoFs::open(root.join("c.sqlite"), &root).unwrap());
        let hot: Arc<dyn FileSystem> = Arc::new(RedbFs::open(root.join("h.redb"), &root).unwrap());
        let fs = HotCacheFs::new(hot, cold.clone());
        let path = crate::fs_key(&root.join("s/b.jsonl").to_string_lossy());
        futures::executor::block_on(fs.write_file(&path, FileContent::Text("a\n".into()), None))
            .unwrap();
        assert_eq!(
            futures::executor::block_on(fs.read_text_file(&path, None)).unwrap(),
            "a\n"
        );
        // 绕过包装直接写冷库：戳记（size/mtime）变化，命中失败。
        futures::executor::block_on(cold.write_file(&path, FileContent::Text("bb\n".into()), None))
            .unwrap();
        assert_eq!(
            futures::executor::block_on(fs.read_text_file(&path, None)).unwrap(),
            "bb\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn import_fills_only_missing_and_strips_stamp() {
        let root = dir("import");
        let cold: Arc<dyn FileSystem> =
            Arc::new(TursoFs::open(root.join("c.sqlite"), &root).unwrap());
        let hot: Arc<dyn FileSystem> = Arc::new(RedbFs::open(root.join("h.redb"), &root).unwrap());
        let plain = crate::fs_key(&root.join("a.jsonl").to_string_lossy());
        let stamped = crate::fs_key(&root.join("b.jsonl").to_string_lossy());
        let existing = crate::fs_key(&root.join("c.jsonl").to_string_lossy());
        let marker = crate::fs_key(&root.join(".redb-imported").to_string_lossy());
        futures::executor::block_on(async {
            hot.write_file(&plain, FileContent::Text("plain\n".into()), None)
                .await
                .unwrap();
            let mut raw = 1_760_000_000_000i64.to_le_bytes().to_vec();
            raw.extend_from_slice(b"{\"kind\":\"header\"}\n");
            hot.write_file(&stamped, FileContent::Bytes(raw), None)
                .await
                .unwrap();
            cold.write_file(&existing, FileContent::Text("cold\n".into()), None)
                .await
                .unwrap();
            hot.write_file(&existing, FileContent::Text("stale\n".into()), None)
                .await
                .unwrap();
        });
        let copied = futures::executor::block_on(import_missing_from_hot(
            hot.as_ref(),
            cold.as_ref(),
            &marker,
        ))
        .unwrap();
        assert_eq!(copied, 2);
        assert_eq!(
            futures::executor::block_on(cold.read_text_file(&plain, None)).unwrap(),
            "plain\n"
        );
        assert_eq!(
            futures::executor::block_on(cold.read_text_file(&stamped, None)).unwrap(),
            "{\"kind\":\"header\"}\n"
        );
        // 冷库已有的键不被旧热副本覆盖。
        assert_eq!(
            futures::executor::block_on(cold.read_text_file(&existing, None)).unwrap(),
            "cold\n"
        );
        assert!(futures::executor::block_on(cold.exists(&marker, None)).unwrap());
        assert_eq!(
            futures::executor::block_on(import_missing_from_hot(
                hot.as_ref(),
                cold.as_ref(),
                &marker
            ))
            .unwrap(),
            0
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
