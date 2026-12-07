//! JSONL 会话文件的**行级段化内核**（2026-12-06，entry 行表）。
//!
//! 背景：会话日志仍是 v4 JSONL（header + 逐行 mutation），但库后端不再把它
//! 当整块 BLOB 存取：
//!
//! - `.jsonl` 键 → `entries(path, ord, seq, kind, entry_type, parent_id,
//!   bytes)` 行表；重写只重建该键的行，追加只插新行（不再整块读改写）。
//! - 其它键（`.jsonl.tmp` 暂存、`.jsonl.imported` 留档、杂项）仍是 BLOB；
//!   `rename` 跨后缀时按目标后缀段化 / 反段化。
//!
//! 本模块只做**纯字节切分与元数据抽取**，不碰任何后端：两个后端共用同一
//! 判据，行形态才不会漂移。
//!
//! 行序用调用方给的 `ord`（文件内 0 基数行号），`seq` 是行内 JSON 自带的
//! mutation 序号（header 为 0；解析不出的撕裂尾行为 `None`）。分页游标按
//! `ord`，`seq` 只作骨架展示/校验。

use serde_json::Value;

use crate::error::{FileError, FileErrorCode};

/// 单条 entry 字节上限（默认 16 MiB）：一条消息/记录超限 = Invalid。
/// 整文件上限（[`crate::check_size`]，64 MiB）仍单独保留。
/// 覆盖用 `MIRACH_ENTRY_MAX_BYTES`。
pub fn check_entry_size(size: u64, key: &str) -> Result<(), FileError> {
    let limit = std::env::var("MIRACH_ENTRY_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(16 * 1024 * 1024);
    if size > limit {
        return Err(FileError::new(
            FileErrorCode::Invalid,
            format!("entry exceeds {limit} bytes ({size})"),
        )
        .with_path(key));
    }
    Ok(())
}

/// 该键是否走行级段化。只有会话日志本身是 `.jsonl`；暂存/留档后缀刻意
/// 不段化，`rename` 时再按目标后缀转换。
pub fn is_segmented_key(key: &str) -> bool {
    key.ends_with(".jsonl")
}

/// 一行 JSONL 的元数据视图（含原始字节，末尾保留 `\n`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentLine<'a> {
    /// JSON 里的 mutation `seq`；header = `Some(0)`；撕裂尾行 = `None`。
    pub seq: Option<u64>,
    /// `header` / `entry` / `record` / `lane` / `fact` / `partial`。
    pub kind: &'a str,
    /// entry/record 的 `type`（其它行为 `None`）。
    pub entry_type: Option<String>,
    /// entry 的 `parentId`。
    pub parent_id: Option<String>,
    /// entry/record 的 `id`（分支回溯按 id 建图）。
    pub id: Option<String>,
    /// entry 的 `lane` / lane mutation 的 `lane`。
    pub lane: Option<String>,
    /// lane mutation 的 `leafId`（分支计数从最新 main 叶子回溯）。
    pub leaf_id: Option<String>,
    /// 原始行字节（含结尾换行，若有）。
    pub bytes: &'a [u8],
}

pub const KIND_HEADER: &str = "header";
pub const KIND_ENTRY: &str = "entry";
pub const KIND_RECORD: &str = "record";
pub const KIND_LANE: &str = "lane";
pub const KIND_FACT: &str = "fact";
pub const KIND_PARTIAL: &str = "partial";

/// 按 `\n` 切行（保留换行符），并尽力抽取元数据。
///
/// 解析失败的行**不是错误**：会话存储允许撕裂尾行，按 `partial` 保留
/// 原始字节，后续 append 拼接后可重新解析。空输入 → 空列表；单独一个
/// `\n` 也是一行 `partial`。
pub fn split_segment_lines<'a>(
    bytes: &'a [u8],
    key: &str,
) -> Result<Vec<SegmentLine<'a>>, FileError> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            out.push(line_at(&bytes[start..=index], key)?);
            start = index + 1;
        }
    }
    if start < bytes.len() {
        out.push(line_at(&bytes[start..], key)?);
    }
    Ok(out)
}

fn line_at<'a>(line: &'a [u8], key: &str) -> Result<SegmentLine<'a>, FileError> {
    check_entry_size(line.len() as u64, key)?;
    let json = line.strip_suffix(b"\n").unwrap_or(line);
    let Ok(value) = serde_json::from_slice::<Value>(json) else {
        return Ok(SegmentLine {
            seq: None,
            kind: KIND_PARTIAL,
            entry_type: None,
            parent_id: None,
            id: None,
            lane: None,
            leaf_id: None,
            bytes: line,
        });
    };
    let kind = match value.get("kind").and_then(Value::as_str) {
        Some(KIND_HEADER) => KIND_HEADER,
        Some(KIND_ENTRY) => KIND_ENTRY,
        Some(KIND_RECORD) => KIND_RECORD,
        Some(KIND_LANE) => KIND_LANE,
        Some(KIND_FACT) => KIND_FACT,
        // 未知 kind 仍算完整行（partial 只表示"不是合法 JSON"）。
        Some(_) => KIND_PARTIAL,
        None => KIND_PARTIAL,
    };
    let seq = if kind == KIND_HEADER {
        Some(0)
    } else {
        value.get("seq").and_then(Value::as_u64)
    };
    let entry_type = value
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let parent_id = value
        .get("parentId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let id = value.get("id").and_then(Value::as_str).map(str::to_string);
    let lane = value
        .get("lane")
        .and_then(Value::as_str)
        .map(str::to_string);
    let leaf_id = value
        .get("leafId")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(SegmentLine {
        seq,
        kind,
        entry_type,
        parent_id,
        id,
        lane,
        leaf_id,
        bytes: line,
    })
}

/// 骨架行（不含 payload）——两阶段查询的第一阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryMetaRow {
    pub ord: u64,
    pub seq: Option<u64>,
    pub kind: String,
    pub entry_type: Option<String>,
    pub parent_id: Option<String>,
    /// entry/record 的 `id`。
    pub id: Option<String>,
    /// entry/lane 的 lane 名。
    pub lane: Option<String>,
    /// lane 行的 `leafId`。
    pub leaf_id: Option<String>,
    /// payload 字节数（分页/预取判据）。
    pub len: u64,
}

/// 分页行（含 payload）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRow {
    pub meta: EntryMetaRow,
    pub bytes: Vec<u8>,
}

impl EntryMetaRow {
    pub fn from_line(ord: u64, line: &SegmentLine<'_>) -> Self {
        Self {
            ord,
            seq: line.seq,
            kind: line.kind.to_string(),
            entry_type: line.entry_type.clone(),
            parent_id: line.parent_id.clone(),
            id: line.id.clone(),
            lane: line.lane.clone(),
            leaf_id: line.leaf_id.clone(),
            len: line.bytes.len() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines_and_extracts_metadata() {
        let text = b"{\"kind\":\"header\",\"version\":4}\n{\"kind\":\"entry\",\"seq\":3,\"type\":\"message\",\"parentId\":\"p\"}\n{\"kind\":\"fact\",\"seq\":4,\"fact\":\"name\",\"name\":null}\ntorn";
        let rows = split_segment_lines(text, "x.jsonl").unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].kind, KIND_HEADER);
        assert_eq!(rows[0].seq, Some(0));
        assert_eq!(rows[1].kind, KIND_ENTRY);
        assert_eq!(rows[1].seq, Some(3));
        assert_eq!(rows[1].entry_type.as_deref(), Some("message"));
        assert_eq!(rows[1].parent_id.as_deref(), Some("p"));
        assert!(rows[1].bytes.ends_with(b"\n"));
        assert_eq!(rows[3].kind, KIND_PARTIAL);
        assert_eq!(rows[3].seq, None);
        assert_eq!(rows[3].bytes, b"torn");
    }

    #[test]
    fn newline_alone_is_a_partial_line_and_empty_is_no_rows() {
        assert!(split_segment_lines(b"", "x.jsonl").unwrap().is_empty());
        let rows = split_segment_lines(b"\n", "x.jsonl").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, KIND_PARTIAL);
        assert_eq!(rows[0].bytes, b"\n");
    }

    #[test]
    fn segmented_keys_are_jsonl_only() {
        assert!(is_segmented_key("/a/b.jsonl"));
        assert!(!is_segmented_key("/a/b.jsonl.tmp"));
        assert!(!is_segmented_key("/a/b.jsonl.imported"));
        assert!(is_segmented_key("/a/b.progress.jsonl"));
        assert!(!is_segmented_key("/a/b.txt"));
    }
}
