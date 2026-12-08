//! Conformance: the JSONL session storage over the redb-backed `FileSystem`.
//!
//! Proves the "no JSON files" swap mechanism: the whole session journal lives in
//! a redb database while every replay/reducer/lease step stays the production
//! JSONL code. No real file may appear on disk.

use std::sync::Arc;

use rpi_tools::env::FileSystem;
use rpi_tools::redb_fs::RedbFs;

use super::*;
use crate::session::memory::{CounterIdGenerator, FakeClock};
use crate::session::types::ProvisionedKind;

fn temp_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("rpi-jsonl-redb-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn message(id: &str, text: &str) -> ProvisionedEntry {
    ProvisionedEntry {
        id: id.into(),
        kind: ProvisionedKind::Message {
            message: rpi_ai::UserMessage::new(text, 1).into(),
            terminate: None,
        },
    }
}

fn fs_for(root: &std::path::Path) -> Arc<dyn FileSystem> {
    Arc::new(RedbFs::open(root.join("sessions.redb"), root).unwrap())
}

#[tokio::test]
async fn session_history_roundtrips_in_redb_and_never_touches_disk() {
    let root = temp_root("roundtrip");
    let path = format!("{}/s/--work--/history.jsonl", root.display());
    let fs = fs_for(&root);
    let clock = Arc::new(FakeClock::new());
    let ids = Arc::new(CounterIdGenerator::new());
    let header = JsonlV4Header::new("redb-compat".into(), 1, "/work".into(), None, None, None);
    let storage =
        JsonlSessionStorage::create(fs.clone(), &path, header, clock.clone(), ids.clone())
            .await
            .unwrap();
    storage
        .append_entry(message("e1", "hello db"), "main")
        .await
        .unwrap();
    storage
        .append_entry(message("e2", "still db"), "main")
        .await
        .unwrap();
    assert_eq!(storage.get_stats().await.unwrap().message_count, 2);
    // 关键：真实文件不存在，内容全在 redb 里
    assert!(
        !std::path::Path::new(&path).exists(),
        "jsonl file must not exist on disk"
    );
    assert!(storage.get_entry("e1").await.unwrap().is_some());
    drop(storage);

    // 重新从同一 redb 载入：条目完整（replay 走生产 JSONL 解码）
    let reopened = JsonlSessionStorage::load(fs, &path, clock, ids)
        .await
        .unwrap();
    assert_eq!(reopened.get_stats().await.unwrap().message_count, 2);
    assert!(reopened.get_entry("e1").await.unwrap().is_some());
    assert!(reopened.get_entry("e2").await.unwrap().is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(feature = "libsql-fs")]
#[tokio::test]
async fn session_history_roundtrips_in_sqlite_and_never_touches_disk() {
    use rpi_tools::libsql_fs::TursoFs;
    rpi_tools::libsql_fs::ensure_initialized().unwrap();
    let root = temp_root("sqlite");
    let path = format!("{}/s/--work--/history.jsonl", root.display());
    let fs: Arc<dyn FileSystem> =
        Arc::new(TursoFs::open(root.join("sessions.sqlite"), &root).unwrap());
    let clock = Arc::new(FakeClock::new());
    let ids = Arc::new(CounterIdGenerator::new());
    let header = JsonlV4Header::new("sqlite-compat".into(), 1, "/work".into(), None, None, None);
    let storage =
        JsonlSessionStorage::create(fs.clone(), &path, header, clock.clone(), ids.clone())
            .await
            .unwrap();
    storage
        .append_entry(message("e1", "hello sql"), "main")
        .await
        .unwrap();
    assert_eq!(storage.get_stats().await.unwrap().message_count, 1);
    assert!(
        !std::path::Path::new(&path).exists(),
        "jsonl file must not exist on disk"
    );
    drop(storage);
    let reopened = JsonlSessionStorage::load(fs, &path, clock, ids)
        .await
        .unwrap();
    assert_eq!(reopened.get_stats().await.unwrap().message_count, 1);
    assert!(reopened.get_entry("e1").await.unwrap().is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(feature = "libsql-fs")]
#[tokio::test]
async fn session_history_roundtrips_in_libsql_and_never_touches_disk() {
    use rpi_tools::libsql_fs::TursoFs;
    rpi_tools::libsql_fs::ensure_initialized().unwrap();
    let root = temp_root("libsql");
    let path = format!("{}/s/--work--/history.jsonl", root.display());
    let fs: Arc<dyn FileSystem> =
        Arc::new(TursoFs::open(root.join("sessions.turso"), &root).unwrap());
    let clock = Arc::new(FakeClock::new());
    let ids = Arc::new(CounterIdGenerator::new());
    let header = JsonlV4Header::new("libsql-compat".into(), 1, "/work".into(), None, None, None);
    let storage =
        JsonlSessionStorage::create(fs.clone(), &path, header, clock.clone(), ids.clone())
            .await
            .unwrap();
    storage
        .append_entry(message("e1", "hello turso"), "main")
        .await
        .unwrap();
    assert_eq!(storage.get_stats().await.unwrap().message_count, 1);
    assert!(
        !std::path::Path::new(&path).exists(),
        "jsonl file must not exist on disk"
    );
    drop(storage);
    let reopened = JsonlSessionStorage::load(fs, &path, clock, ids)
        .await
        .unwrap();
    assert_eq!(reopened.get_stats().await.unwrap().message_count, 1);
    assert!(reopened.get_entry("e1").await.unwrap().is_some());
    let _ = std::fs::remove_dir_all(&root);
}
