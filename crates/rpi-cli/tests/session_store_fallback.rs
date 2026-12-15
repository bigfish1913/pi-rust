//! hot 后端的降级约定：热缓存（redb）被**另一个进程**占着而打不开时，
//! 会话面必须直读冷库（唯一真相）而不是整体打不开。
//!
//! 父进程先写冷库会话 A；子进程（本测试二进制自身）打开热缓存、写自己的
//! 会话 B 并持锁；父进程再 `session_fs`（hot 后端）→ redb 打开失败 → 回退
//! 冷库 → 仍能读到 A。子进程用不同会话，覆盖真实双进程并发场景。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rpi_cli::session::session_fs;
use rpi_tools::env::{FileContent, FileSystem};
use rpi_tools::{fs_key, libsql_fs::TursoFs, redb_fs::RedbFs};

fn root(tag: &str) -> PathBuf {
    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "rpi-session-hot-fallback-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// env 是进程级的，两个用例串行进出。
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap()
}

/// 子进程角色：设置 `RPITEST_HOLD_REDB` 时打开热缓存、写会话 B 并持锁。
/// 未设置时在父进程的常规跑批里直接返回。
#[test]
fn hot_lock_holder_child() {
    let Ok(db) = std::env::var("RPITEST_HOLD_REDB") else {
        return;
    };
    let root = PathBuf::from(std::env::var("RPITEST_ROOT").unwrap());
    let hot = RedbFs::open(&db, &root).unwrap();
    let key = fs_key(&root.join("default/sess-b.jsonl").to_string_lossy());
    futures::executor::block_on(hot.write_file(&key, FileContent::Text("B\n".into()), None))
        .unwrap();
    std::fs::write(root.join("ready"), b"1").unwrap();
    // 父进程杀掉之前一直持着 redb 的文件锁。
    std::thread::sleep(Duration::from_secs(30));
}

fn wait_for(path: &Path) {
    let started = Instant::now();
    while !path.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "child did not become ready"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hot_cache_held_by_another_process_falls_back_to_cold() {
    let root = root("t0");
    let _env = env_lock();
    let cold_db = root.join(".store.sqlite");
    let hot_db = root.join(".store.redb");
    let session = fs_key(&root.join("default/sess-a.jsonl").to_string_lossy());
    let cold = TursoFs::open(&cold_db, &root).unwrap();
    futures::executor::block_on(cold.write_file(&session, FileContent::Text("A\n".into()), None))
        .unwrap();
    drop(cold);

    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "hot_lock_holder_child", "--nocapture"])
        .env("RPITEST_HOLD_REDB", &hot_db)
        .env("RPITEST_ROOT", &root)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&root.join("ready"));

    // 子进程的 redb 还持着锁：本进程的 hot 打开必须失败并回退冷库。
    std::env::set_var("MIRACH_SESSION_STORE", "db");
    std::env::set_var("MIRACH_SESSION_BACKEND", "hot");
    let fs = session_fs(&root, &root).expect("hot cache blocked by another process must fall back");
    std::env::remove_var("MIRACH_SESSION_STORE");
    std::env::remove_var("MIRACH_SESSION_BACKEND");

    // 不同会话（A 属于本进程、B 属于子进程）仍从冷库可读。
    let bytes = futures::executor::block_on(fs.read_binary_file(&session, None)).unwrap();
    assert_eq!(String::from_utf8(bytes).unwrap(), "A\n");

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&root);
}

/// 热缓存与独立 redb 库分文件：缓存命中过的会话切回 redb 后仍是原始 JSONL，
/// 不带 8 字节缓存戳记。
#[test]
fn hot_cache_then_switch_to_redb_keeps_raw_history() {
    let _env = env_lock();
    let root = root("t1");
    let key = fs_key(&root.join("default/sess-h.jsonl").to_string_lossy());
    let raw = "{\"kind\":\"header\"}
{\"kind\":\"entry\"}
";
    std::env::set_var("MIRACH_SESSION_STORE", "db");
    std::env::set_var("MIRACH_SESSION_BACKEND", "hot");
    let hot = session_fs(&root, &root).unwrap();
    futures::executor::block_on(hot.write_file(&key, FileContent::Text(raw.into()), None)).unwrap();
    // 读一次让热缓存命中并写入缓存文件（老实现会写进独立库共用的文件）。
    let _ = futures::executor::block_on(hot.read_binary_file(&key, None)).unwrap();
    assert!(root.join(".store.cache.redb").exists());

    std::env::set_var("MIRACH_SESSION_BACKEND", "redb");
    let redb = session_fs(&root, &root).unwrap();
    let got = futures::executor::block_on(redb.read_binary_file(&key, None)).unwrap();
    assert_eq!(String::from_utf8(got).unwrap(), raw);
    std::env::remove_var("MIRACH_SESSION_STORE");
    std::env::remove_var("MIRACH_SESSION_BACKEND");
    let _ = std::fs::remove_dir_all(&root);
}

/// 迁移把旧 `.store.redb` 改名成 cache 后，再 open 原路径必须新建库并写进去，
/// 不能被进程内缓存拿回已改名的句柄（reviewer 在 macOS 复现）。
#[test]
fn legacy_redb_migration_reopens_original_path() {
    let _env = env_lock();
    let root = root("t2");
    let legacy = root.join(".store.redb");
    let old = fs_key(&root.join("default/sess-old.jsonl").to_string_lossy());
    {
        let fs = RedbFs::open(&legacy, &root).unwrap();
        futures::executor::block_on(fs.write_file(&old, FileContent::Text("old\n".into()), None))
            .unwrap();
    }

    std::env::set_var("MIRACH_SESSION_STORE", "db");
    std::env::set_var("MIRACH_SESSION_BACKEND", "redb");
    let fs = session_fs(&root, &root).unwrap();
    let fresh = fs_key(&root.join("default/sess-new.jsonl").to_string_lossy());
    futures::executor::block_on(fs.write_file(&fresh, FileContent::Text("new\n".into()), None))
        .unwrap();

    eprintln!(
        "DIR {:?}",
        std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
    assert!(
        legacy.is_file(),
        "original path must be recreated, not the cache"
    );
    assert!(root.join(".store.cache.redb").is_file());
    assert_eq!(
        std::fs::metadata(&legacy).unwrap().len() > 0,
        true,
        "write must land in the recreated store"
    );

    // 重启模拟：删掉 cache，再用新进程从独立库读回刚写的键。
    drop(fs);
    rpi_cli::session::clear_fs_cache_for_tests();
    std::fs::remove_file(root.join(".store.cache.redb")).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "redb_store_reader_child"])
        .env("RPITEST_READ_KEY", &fresh)
        .env("RPITEST_ROOT", &root)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "fresh process must read the rebuilt store"
    );
    assert_eq!(
        std::fs::read(root.join("read-result")).unwrap(),
        b"new
"
    );

    // 旧会话已经从改名前的库补进冷库。
    let cold = TursoFs::open(root.join(".store.sqlite"), &root).unwrap();
    assert_eq!(
        futures::executor::block_on(cold.read_text_file(&old, None)).unwrap(),
        "old\n"
    );

    std::env::remove_var("MIRACH_SESSION_STORE");
    std::env::remove_var("MIRACH_SESSION_BACKEND");
    let _ = std::fs::remove_dir_all(&root);
}

/// 子进程：新进程里从重建的独立库读键（模拟重启；父进程会先删掉 cache）。
#[test]
fn redb_store_reader_child() {
    let Ok(key) = std::env::var("RPITEST_READ_KEY") else {
        return;
    };
    let root = PathBuf::from(std::env::var("RPITEST_ROOT").unwrap());
    let fs = RedbFs::open(root.join(".store.redb"), &root).unwrap();
    let bytes = futures::executor::block_on(fs.read_binary_file(&key, None)).unwrap();
    std::fs::write(root.join("read-result"), bytes).unwrap();
}
