//! Mirrors `packages/agent/src/harness` (tools + env + session + compaction).
//!
//! M4 scope: `ExecutionEnv` trait + `OsExecutionEnv` + `InMemoryExecutionEnv` +
//! file-mutation-queue + read/write/edit/bash tools + edit-diff + utils
//! (truncate, shell-output, image, path-utils). Session/compaction arrive in M5
//! (these live in `pi-harness`, not here).
//!
//! Workspace dep chain: `pi-telemetry → pi-ai → pi-agent → pi-tools →
//! pi-harness → pi-cli`. `pi-tools` depends on `pi-agent` (for the `AgentTool`
//! trait) and `pi-ai` (for `Tool`/content types).

#![forbid(unsafe_code)]

pub mod env;
pub mod error;
pub mod file_io;
pub mod file_mutation_queue;
pub mod image;
pub mod image_processing;
pub mod in_memory;
pub mod os_env;
pub mod output_decode;
pub mod path_utils;
use std::path::Path;

/// 单文件字节上限（默认 64 MiB）：超过 = Invalid，不把桌面端撑到 OOM。
/// 覆盖用 `MIRACH_FS_MAX_BYTES`。
pub fn check_size(size: u64, key: &str) -> Result<(), crate::error::FileError> {
    let limit = std::env::var("MIRACH_FS_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(64 * 1024 * 1024);
    if size > limit {
        return Err(crate::error::FileError::new(
            crate::error::FileErrorCode::Invalid,
            format!("file exceeds {limit} bytes ({size})"),
        )
        .with_path(key));
    }
    Ok(())
}

/// 库键归一：反斜杠 → `/`，折叠 `.`/`..`，保留盘符/UNC 前缀。
pub fn normalize(path: &Path) -> String {
    let mut out: Vec<String> = Vec::new();
    let raw = path.to_string_lossy().replace('\\', "/");
    let (prefix, rest) = if raw.len() >= 2 && raw.as_bytes()[1] == b':' {
        (&raw[..2], &raw[2..])
    } else if raw.starts_with("//") {
        ("//", &raw[2..])
    } else {
        ("", raw.as_str())
    };
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other.to_string()),
        }
    }
    let joined = out.join("/");
    if prefix.is_empty() {
        format!("/{joined}")
    } else if prefix == "//" {
        format!("//{joined}")
    } else {
        format!("{prefix}/{joined}")
    }
}

/// 归一键 → 自身 + 全部祖先前缀（递归建目录用；跳过盘符片段）。
pub fn dir_prefixes(key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc = String::new();
    for part in key.split('/') {
        if part.is_empty() {
            continue;
        }
        if acc.is_empty() && part.ends_with(':') {
            acc = part.to_string();
            continue;
        }
        acc = if acc.is_empty() {
            part.to_string()
        } else {
            format!("{acc}/{part}")
        };
        out.push(acc.clone());
    }
    if out.is_empty() {
        out.push(key.to_string());
    }
    out
}

/// 前缀区间上界（排他）：末字符 +1；全 0xFF 时去掉末字符再 +1，空串用 􏿿。
pub fn prefix_upper_bound(prefix: &str) -> String {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        if let Some(next) = char::from_u32(last as u32 + 1) {
            chars.push(next);
            return chars.into_iter().collect();
        }
    }
    "􏿿".to_string()
}

/// 把外部传入的路径串归一成库键。
pub fn fs_key(path: &str) -> String {
    normalize(Path::new(path))
}

#[cfg(feature = "hot-fs")]
pub mod hot_fs;
#[cfg(any(feature = "redb-fs", feature = "libsql-fs"))]
pub mod jsonl_segment;
#[cfg(feature = "libsql-fs")]
pub mod libsql_fs;
#[cfg(feature = "redb-fs")]
pub mod redb_fs;
pub mod shell_output;
#[cfg(feature = "libsql-fs")]
pub mod sql;
pub mod truncate;

pub mod utils {
    pub mod git;
    pub mod open_browser;
}

pub mod tools;
pub use tools::{
    create_bash_tool, create_edit_tool, create_powershell_tool, create_read_tool,
    create_write_tool, BashExecution, BashPrepare, BashToolOptions, ExecutionToolContext,
    ProcessedImage, ReadImageProcessor, ReadToolOptions,
};

pub use env::{
    ExecutionEnv, FileContent, FileInfo, FileKind, FileSystem, Shell, ShellExecOptions,
    ShellOutput, WriterLease,
};
pub use error::{
    io_to_file_code, io_to_file_error, ExecutionError, ExecutionErrorCode, FileError, FileErrorCode,
};
pub use file_mutation_queue::{
    get_mutation_queue_key, with_file_mutation_queue, MutatingEnv, MutationQueueRegistry,
};
pub use image::{detect_supported_image_mime_type, encode_base64};
pub use in_memory::{InMemoryExecutionEnv, ShellScript};
pub use os_env::{is_host_private_env, OsExecutionEnv, HOST_PRIVATE_ENV};
pub use path_utils::{normalize_tool_path, resolve_read_tool_path, resolve_tool_path};
pub use truncate::{
    format_size, split_lines_for_counting, truncate_head, truncate_line, truncate_tail,
    TruncateLineOutput, TruncationLimit, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES,
    DEFAULT_MAX_LINES,
};
