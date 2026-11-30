//! Session-scoped **task change summary** (issue #489, part B).
//!
//! Hosts render a "changed files" surface for the running task (ZCode v4 calls
//! it `activeTaskChangeSummary`) without shelling out to `git diff --numstat
//! HEAD` (which reports the whole worktree, including the user's own edits) or
//! re-parsing tool-call JSON. The summary is derived from the session's own
//! tool results. Counts come from the tools' unified patches, with numbered
//! display diffs as a fallback for results that only contain a display diff.
//!
//! Honest limits (documented, not papered over):
//! - a file whose diff was skipped (`details.diff_skipped`, e.g. content too
//!   large / diff budget exhausted) is still listed and contributes `0/0` to
//!   the known line counts. The new content alone cannot describe an overwrite;
//! - only tool results for mutating tools are counted; anything an extension
//!   changes through its own code path is out of scope until the extension
//!   reports it (the same boundary the CLI draws).

use std::collections::HashMap;

use rpi_ai::types::Content;

use crate::message::AgentMessage;

/// Tool names whose results describe on-disk changes. Kept in one place so the
/// TUI and embedding hosts agree (and so new aliases land here first).
pub const MUTATING_TOOLS: &[&str] = &[
    "edit",
    "hashline_edit",
    "ast_edit",
    "write",
    "multiedit",
    "multi_edit",
];

/// One file touched by the current task.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskChangedFile {
    /// Path supplied to the tool, including significant whitespace.
    pub path: String,
    pub added: u64,
    pub removed: u64,
}

/// Aggregated per-session change summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct TaskChangeSummary {
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
    /// Per-file rows in first-seen order.
    pub items: Vec<TaskChangedFile>,
}

fn tool_path(arguments: &serde_json::Value) -> Option<String> {
    let obj = arguments.as_object()?;
    for key in ["path", "file_path", "filePath", "filename", "file"] {
        if let Some(value) = obj
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_owned());
        }
    }
    None
}

fn count_change_lines<'a>(lines: impl Iterator<Item = &'a str>) -> (u64, u64) {
    let mut added = 0;
    let mut removed = 0;
    for line in lines {
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

fn count_changes(details: &serde_json::Value) -> (u64, u64) {
    if let Some(counts) = details.get("line_changes") {
        if let (Some(added), Some(removed)) = (counts["added"].as_u64(), counts["removed"].as_u64())
        {
            return (added, removed);
        }
    }
    if let Some(patch) = details.get("patch").and_then(serde_json::Value::as_str) {
        // The tools emit one file per patch. Skip headers, then count every
        // change line in the hunks, including blank lines and literal +++/---.
        return count_change_lines(patch.lines().skip_while(|line| !line.starts_with("@@ ")));
    }
    if let Some(diff) = details.get("diff").and_then(serde_json::Value::as_str) {
        // A display diff prefixes each change with a sign and line number.
        return count_change_lines(diff.lines().filter(|line| {
            line.strip_prefix(['+', '-'])
                .and_then(|body| body.trim_start_matches(' ').split_once(' '))
                .is_some_and(|(number, _)| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
        }));
    }
    (0, 0)
}

/// Build the summary for a session's message list (assistant tool calls +
/// their tool results). Pure function over the transcript: no filesystem, no
/// git, no clock.
pub fn task_change_summary(messages: &[AgentMessage]) -> TaskChangeSummary {
    let mut pending = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut by_path: HashMap<String, (u64, u64)> = HashMap::new();
    for message in messages {
        let result = match message {
            AgentMessage::Assistant(assistant) => {
                for block in &assistant.content {
                    if let Content::ToolCall(call) = block {
                        if MUTATING_TOOLS.contains(&call.name.as_str()) {
                            pending.insert((call.id.as_str(), call.name.as_str()), &call.arguments);
                        }
                    }
                }
                continue;
            }
            AgentMessage::ToolResult(result) => result,
            _ => continue,
        };
        let Some(arguments) =
            pending.remove(&(result.tool_call_id.as_str(), result.tool_name.as_str()))
        else {
            continue;
        };
        if result.is_error {
            continue;
        }
        let Some(path) = tool_path(arguments) else {
            continue;
        };
        let (added, removed) = result.details.as_ref().map(count_changes).unwrap_or((0, 0));
        let entry = by_path.entry(path.clone()).or_insert_with(|| {
            order.push(path.clone());
            (0, 0)
        });
        entry.0 = entry.0.saturating_add(added);
        entry.1 = entry.1.saturating_add(removed);
    }

    let mut summary = TaskChangeSummary::default();
    for path in order {
        let (added, removed) = by_path[&path];
        summary.items.push(TaskChangedFile {
            path,
            added,
            removed,
        });
        summary.additions = summary.additions.saturating_add(added);
        summary.deletions = summary.deletions.saturating_add(removed);
    }
    summary.files = summary.items.len() as u64;
    summary
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn assistant(content: serde_json::Value, timestamp: i64) -> AgentMessage {
        serde_json::from_value(json!({
            "kind": "assistant",
            "role": "assistant",
            "content": content,
            "api": "openai-completions",
            "provider": "test",
            "model": "test-model",
            "usage": { "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
            "stopReason": "tooluse",
            "timestamp": timestamp,
        }))
        .expect("assistant message")
    }

    fn tool_result(call_id: &str, name: &str, details: serde_json::Value) -> AgentMessage {
        serde_json::from_value(json!({
            "kind": "tool_result",
            "role": "toolResult",
            "toolCallId": call_id,
            "toolName": name,
            "content": [{ "type": "text", "text": "ok" }],
            "details": details,
            "isError": false,
            "timestamp": 2,
        }))
        .expect("tool result message")
    }

    #[test]
    fn counts_added_and_removed_for_edited_files() {
        let messages = vec![
            assistant(
                json!([{
                    "type": "toolCall",
                    "id": "c1",
                    "name": "edit",
                    "arguments": { "path": "src/lib.rs" }
                }]),
                1,
            ),
            tool_result(
                "c1",
                "edit",
                json!({
                    "diff": "-1 removed one\n+1 added one\n+2 added two\n"
                }),
            ),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.additions, 2);
        assert_eq!(summary.deletions, 1);
        assert_eq!(
            summary.items,
            vec![TaskChangedFile {
                path: "src/lib.rs".into(),
                added: 2,
                removed: 1
            }]
        );
    }

    #[test]
    fn sums_repeated_edits_of_the_same_file() {
        let messages = vec![
            assistant(
                json!([
                    { "type": "toolCall", "id": "c1", "name": "edit", "arguments": { "file_path": "src\\a.rs" } },
                    { "type": "toolCall", "id": "c2", "name": "write", "arguments": { "path": "src\\a.rs", "content": "one\ntwo\nthree\n" } }
                ]),
                1,
            ),
            tool_result("c1", "edit", json!({ "diff": "+1 x\n" })),
            tool_result(
                "c2",
                "write",
                json!({ "diff": "+1 one\n+2 two\n+3 three\n" }),
            ),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.additions, 4);
        assert_eq!(summary.items[0].path, "src\\a.rs");
    }

    #[test]
    fn skipped_diff_does_not_count_new_content_as_additions() {
        let messages = vec![
            assistant(
                json!([{
                    "type": "toolCall",
                    "id": "c1",
                    "name": "write",
                    "arguments": { "path": "big.txt", "content": "a\nb\nc\n" }
                }]),
                1,
            ),
            tool_result(
                "c1",
                "write",
                json!({ "diff_skipped": "content_too_large" }),
            ),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.additions, 0);
        assert_eq!(summary.deletions, 0);
    }

    #[test]
    fn skipped_large_preview_keeps_derived_line_counts() {
        let messages = [
            assistant(
                json!([{ "type": "toolCall", "id": "c1", "name": "write", "arguments": { "path": "large.txt" } }]),
                1,
            ),
            tool_result(
                "c1",
                "write",
                json!({
                    "diff_skipped": "output_too_large",
                    "line_changes": { "added": 50_000, "removed": 2 }
                }),
            ),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!((summary.additions, summary.deletions), (50_000, 2));
    }

    #[test]
    fn unified_patch_counts_blank_lines_and_header_like_content() {
        let messages = [
            assistant(
                json!([{ "type": "toolCall", "id": "c1", "name": "edit", "arguments": { "path": "note.txt" } }]),
                1,
            ),
            tool_result(
                "c1",
                "edit",
                json!({
                    "diff": "-1 --old\n+1 ++new\n",
                    "patch": "--- note.txt\n+++ note.txt\n@@ -1 +1,2 @@\n---old\n+++new\n+\n"
                }),
            ),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!((summary.additions, summary.deletions), (2, 1));
    }

    #[test]
    fn matches_reused_ids_in_transcript_order_and_counts_each_result_once() {
        let first = tool_result("same", "edit", json!({ "diff": "+1 first\n" }));
        let messages = [
            first.clone(), // A result in the window before its tool call cannot match.
            assistant(
                json!([{ "type": "toolCall", "id": "same", "name": "edit", "arguments": { "path": "first" } }]),
                1,
            ),
            first.clone(),
            first,
            assistant(
                json!([{ "type": "toolCall", "id": "same", "name": "edit", "arguments": { "path": "second" } }]),
                3,
            ),
            tool_result("same", "edit", json!({ "diff": "-1 second\n" })),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!(
            (summary.files, summary.additions, summary.deletions),
            (2, 1, 1)
        );
        assert_eq!(summary.items[0].path, "first");
        assert_eq!(summary.items[1].path, "second");
    }

    #[test]
    fn retains_distinct_path_spellings_in_a_transcript() {
        let paths = ["note", " note", "a/b", "a\\b"];
        let calls: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(id, path)| {
                json!({"type":"toolCall", "id":id.to_string(), "name":"write",
                    "arguments":{"path":path}})
            })
            .collect();
        let mut messages = vec![assistant(json!(calls), 1)];
        messages
            .extend((0..paths.len()).map(|id| tool_result(&id.to_string(), "write", json!({}))));
        let summary = task_change_summary(&messages);
        let actual: Vec<_> = summary
            .items
            .iter()
            .map(|item| item.path.as_str())
            .collect();
        assert_eq!(actual, paths);
    }

    #[test]
    fn ignored_results_are_not_counted() {
        let messages = vec![
            // 非变更工具（read）不计。
            assistant(
                json!([{ "type": "toolCall", "id": "c1", "name": "read", "arguments": { "path": "src/lib.rs" } }]),
                1,
            ),
            tool_result("c1", "read", json!({})),
            // 失败的 edit 不计。
            assistant(
                json!([{ "type": "toolCall", "id": "c2", "name": "edit", "arguments": { "path": "src/lib.rs" } }]),
                2,
            ),
            serde_json::from_value::<AgentMessage>(json!({
                "kind": "tool_result",
                "role": "toolResult",
                "toolCallId": "c2",
                "toolName": "edit",
                "content": [{ "type": "text", "text": "boom" }],
                "details": { "diff": "+nope\n" },
                "isError": true,
                "timestamp": 3
            }))
            .unwrap(),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!(summary.files, 0);
        assert_eq!(summary.additions, 0);
        assert_eq!(summary.items.len(), 0);
    }

    #[test]
    fn files_without_derivable_numbers_are_still_listed() {
        let messages = vec![
            assistant(
                json!([{ "type": "toolCall", "id": "c1", "name": "ast_edit", "arguments": { "path": "t.ts" } }]),
                1,
            ),
            tool_result("c1", "ast_edit", json!({ "diff_skipped": "timeout" })),
        ];
        let summary = task_change_summary(&messages);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.additions, 0);
        assert_eq!(summary.items[0].path, "t.ts");
    }
}
