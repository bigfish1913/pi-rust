//! Optional bounded branch transcript reads, independent of UI/HTTP formats.
use std::sync::Arc;

use rpi_harness::agent_harness::{AgentHarness, AgentLane};
use rpi_harness::session::types::{
    BranchBounds, Entry, EntryOrder, EntryQuery, MessageSummaryQuery, MessageWindowQuery,
    TranscriptPageQuery,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::transcript_projection::{project_entry, project_transcript};

fn request_body(msg: &Value) -> Result<serde_json::Map<String, Value>, String> {
    let mut body = msg.as_object().ok_or("query must be an object")?.clone();
    body.remove("type");
    body.remove("id");
    Ok(body)
}

fn include_parent_ids(value: Option<&Value>) -> Result<bool, String> {
    match value {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "includeParentIds must be a boolean".to_string()),
    }
}

fn query<T: DeserializeOwned>(msg: &Value) -> Result<T, String> {
    serde_json::from_value(Value::Object(request_body(msg)?)).map_err(|error| error.to_string())
}

/// Page the active branch by physical sequence. A continuation may cross
/// internal entries, which are never copied into a display row.
pub(crate) async fn display_page(
    harness: &AgentHarness,
    msg: &Value,
    session: Option<&crate::session::ExtensionSessionCell>,
    max_bytes: Option<usize>,
) -> Result<Value, String> {
    use rpi_harness::session::types::{BranchBounds, EntryCursor, EntryOrder, EntryQuery};
    let limit = msg["limit"].as_u64().unwrap_or(80).clamp(1, 400) as usize;
    let cursor = msg["beforeId"]
        .as_str()
        .map(|id| id.parse::<u64>().map(|after_seq| EntryCursor { after_seq }))
        .transpose()
        .map_err(|_| "invalid history sequence")?;
    let view = harness.session().view("main");
    let leaf = view.get_leaf_id().await.map_err(|e| e.to_string())?;
    if let Some(id) = msg["entryId"].as_str() {
        let entries = harness
            .find_entries_on_branch(
                &EntryQuery {
                    entry_id: Some(id.to_owned()),
                    limit: Some(1),
                    exclude_tool_program_bodies: true,
                    ..Default::default()
                },
                &BranchBounds {
                    start: leaf,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        let row = entries
            .first()
            .map(|entry| display_row(entry, session))
            .transpose()?
            .flatten();
        let row = match (row, max_bytes) {
            (Some(row), Some(budget)) => {
                Some(fit_display_row(row, budget.saturating_sub(b"{\"message\":}".len()))?.0)
            }
            (row, _) => row,
        };
        return Ok(json!({"message": row}));
    }
    let entries = if leaf.is_some() {
        harness
            .find_entries_on_branch(
                &EntryQuery {
                    order: Some(EntryOrder::NewestFirst),
                    cursor,
                    limit: Some(limit + 1),
                    exclude_tool_program_bodies: true,
                    ..Default::default()
                },
                &BranchBounds {
                    start: leaf.clone(),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    let pending = harness.lane("main").has_pending_resume().await;
    let mut page = json!({
        "messages": [], "firstId": u64::MAX.to_string(), "hasMore": false,
        "leafId": leaf, "pendingResume": pending,
    });
    // Reserve the longest possible cursor and one comma per accepted row.
    let budget = max_bytes
        .map(|max| {
            max.checked_sub(display_json_size(&page)?)
                .ok_or_else(|| "Display history exceeds the Host frame budget".to_owned())
        })
        .transpose()?;
    let mut remaining = budget.unwrap_or(0);
    let mut rows = Vec::new();
    let mut consumed: usize = 0;
    for entry in entries.iter().take(limit) {
        if let Some(row) = display_row(entry, session)? {
            let row = if let Some(budget) = budget {
                let (row, size) = fit_display_row(row, budget.saturating_sub(1))?;
                if size + 1 > remaining {
                    break;
                }
                remaining -= size + 1;
                row
            } else {
                row
            };
            rows.push(row);
        }
        consumed += 1;
    }
    rows.reverse();
    page["messages"] = Value::Array(rows);
    page["firstId"] = json!(consumed
        .checked_sub(1)
        .map(|index| entries[index].seq().to_string()));
    page["hasMore"] = json!(consumed < entries.len());
    Ok(page)
}

fn fit_display_row(mut row: Value, budget: usize) -> Result<(Value, usize), String> {
    let size = display_json_size(&row)?;
    if size <= budget {
        return Ok((row, size));
    }
    let omitted = json!({
        "role": "entry",
        "entryId": row["entryId"].take(),
        "content": "Message exceeds the Host history frame limit.",
    });
    let size = display_json_size(&omitted)?;
    if size > budget {
        return Err("Display history row exceeds the Host frame budget".into());
    }
    Ok((omitted, size))
}

fn display_json_size(value: &Value) -> Result<usize, String> {
    serde_json::to_vec(value)
        .map(|json| json.len())
        .map_err(|error| error.to_string())
}

fn display_row(
    entry: &Entry,
    session: Option<&crate::session::ExtensionSessionCell>,
) -> Result<Option<Value>, String> {
    use rpi_extensions::RegisteredRendererKind;
    let mut row = match entry {
        Entry::Compaction(e) => {
            json!({"role":"compactionSummary", "data":{"summary":e.summary,"tokensBefore":e.tokens_before}})
        }
        Entry::BranchSummary(e) => json!({"role":"branchSummary", "data":{"summary":e.summary}}),
        Entry::Custom(e)
            if matches!(e.custom_type.as_str(), "plan-mode" | "todo" | "todo-state") =>
        {
            json!({"role":e.custom_type,"data":e.data})
        }
        Entry::Custom(e) => {
            let rendered = session.and_then(|s| {
                crate::interactive_tui::rpc_render_custom(
                    s,
                    RegisteredRendererKind::Entry,
                    &json!({"customType":e.custom_type,"data":e.data}),
                )
            });
            if rendered.as_ref().is_some_and(|r| r["display"] == false) {
                return Ok(None);
            }
            let text = rendered.as_ref().and_then(rendered_text).or_else(|| {
                let data = e.data.as_ref()?;
                ["summary", "text", "output"].into_iter().find_map(|k| {
                    data[k]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                })
            });
            let Some(text) = text else { return Ok(None) };
            json!({"role":"entry","content":text,"displayType":e.custom_type,"markdown":rendered.as_ref().is_some_and(|r|r["markdown"] == true)})
        }
        Entry::Message(e) => {
            let mut message = project_entry(entry, false)?.expect("message row");
            if let rpi_agent::AgentMessage::Custom(custom) = &e.message {
                if let Some(render)=session.and_then(|s|crate::interactive_tui::rpc_render_custom(s,RegisteredRendererKind::Message,&json!({"customType":custom.role,"content":custom.content,"details":custom.data,"expanded":false,"outputPad":1}))) {
                    if let Some(text)=rendered_text(&render) {message=json!({"role":"entry","content":text,"displayType":custom.role,"markdown":render["markdown"] == true});}
                }
            }
            message
        }
        Entry::ModelChange(e) => {
            json!({"role":"entry","content":format!("Model changed to {}:{}",e.provider,e.model_id)})
        }
        Entry::ThinkingLevel(e) => {
            json!({"role":"entry","content":format!("Thinking level: {}",e.thinking_level)})
        }
        Entry::ActiveTools(e) => {
            json!({"role":"entry","content":format!("Active tools: {}",e.active_tool_names.join(", "))})
        }
    };
    if row["role"] == "assistant" {
        let snapshot = session.and_then(|s| s.lock().ok()?.snapshot_arc());
        if let Some(transform) = crate::interactive_tui::build_markdown_transformer(snapshot) {
            for block in row["content"].as_array_mut().into_iter().flatten() {
                let kind = block["type"].as_str().unwrap_or_default();
                if matches!(kind, "text" | "thinking") {
                    if let Some(raw) = block[kind].as_str() {
                        let output = transform(raw);
                        if output != raw {
                            block["displayText"] = json!(output);
                        }
                    }
                }
            }
        }
    }
    row["entryId"] = json!(entry.id());
    Ok(Some(row))
}

fn rendered_text(result: &Value) -> Option<String> {
    result["lines"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .or_else(|| result["text"].as_str().map(str::to_owned))
}

pub(crate) async fn summaries(harness: &AgentHarness, msg: &Value) -> Result<Value, String> {
    let query: MessageSummaryQuery = query(msg)?;
    let result = harness
        .message_summaries(&query)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::to_value(result).map_err(|error| error.to_string())
}
pub(crate) async fn window(harness: &AgentHarness, msg: &Value) -> Result<Value, String> {
    let include_parent_ids = include_parent_ids(msg.get("includeParentIds"))?;
    let mut body = request_body(msg)?;
    body.remove("includeParentIds");
    let query: MessageWindowQuery =
        serde_json::from_value(Value::Object(body)).map_err(|error| error.to_string())?;
    let page = harness
        .message_window(&query)
        .await
        .map_err(|error| error.to_string())?;
    let messages = page
        .entries
        .iter()
        .map(|entry| {
            project_entry(entry, include_parent_ids)?
                .ok_or_else(|| "unexpected entry in message window".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(
        json!({"messages":messages, "firstId":page.first_id, "lastId":page.last_id,
        "nextBeforeId":page.next_before_id, "nextAfterId":page.next_after_id,
        "hasMoreBefore":page.has_more_before, "hasMoreAfter":page.has_more_after,
        "leafId":page.leaf_id}),
    )
}

/// The transcript request carried by the native RPC command. Retain the raw
/// flag so an explicit null or any other non-boolean keeps its field error.
#[derive(Debug, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct GetMessagesRequest {
    pub(super) limit: Option<u64>,
    pub(super) before_id: Option<String>,
    pub(super) include_parent_ids: Value,
}

impl Default for GetMessagesRequest {
    fn default() -> Self {
        Self {
            limit: None,
            before_id: None,
            include_parent_ids: Value::Bool(false),
        }
    }
}

impl GetMessagesRequest {
    /// Shared Host keeps its own default and cap, and ignores non-string cursors.
    #[cfg(unix)]
    pub(crate) fn for_host(msg: &Value) -> Self {
        Self {
            limit: Some(msg["limit"].as_u64().unwrap_or(100).clamp(1, 400)),
            before_id: msg["beforeId"].as_str().map(str::to_owned),
            include_parent_ids: msg
                .get("includeParentIds")
                .cloned()
                .unwrap_or(Value::Bool(false)),
        }
    }
}

/// The window `get_messages` returns, expressed as a slice range plus whether an
/// older page still exists. `before` is the index of the `beforeId` entry.
fn page_window(
    total: usize,
    limit: usize,
    before: Option<usize>,
) -> (std::ops::Range<usize>, bool) {
    match before {
        Some(index) => {
            let start = index.saturating_sub(limit);
            (start..index, start > 0)
        }
        None => {
            let skip = total.saturating_sub(limit);
            (skip..total, skip > 0)
        }
    }
}

/// Read-only snapshot of the current branch, oldest first. Messages are
/// projected with the same `AgentMessage` encoding the event stream uses, so a
/// client can render a transcript without understanding session entries.
pub(crate) async fn messages(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
    request: GetMessagesRequest,
) -> Result<Value, String> {
    const DEFAULT_LIMIT: u64 = 400;
    let include_parent_ids = include_parent_ids(Some(&request.include_parent_ids))?;
    let limit = (request.limit.unwrap_or(DEFAULT_LIMIT) as usize).max(1);
    // `beforeId` pages backwards: the returned window ends immediately before
    // the entry with that id, so a client can walk a long branch one page at a
    // time instead of always re-reading the tail.
    let before_id = request.before_id.filter(|value| !value.is_empty());
    let selected = harness
        .transcript_page(&TranscriptPageQuery {
            limit,
            before_id: before_id.clone(),
        })
        .await
        .map_err(|error| error.to_string())?;
    let (window, total, has_more, leaf_id) = if let Some(page) = selected {
        // The storage pins/counts the branch using metadata and hydrates only
        // this window. Use its snapshot leaf, not a later lane position.
        (
            project_transcript(page.entries, include_parent_ids)?,
            page.total,
            page.has_more,
            page.leaf_id,
        )
    } else {
        // Legacy/custom storage keeps the original projection and error rules.
        let entries = harness
            .find_entries_on_branch(
                &EntryQuery {
                    order: Some(EntryOrder::OldestFirst),
                    ..Default::default()
                },
                &BranchBounds::default(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let mut items = project_transcript(entries, include_parent_ids)?;
        let total = items.len();
        let before_index = match &before_id {
            Some(before) => Some(
                items
                    .iter()
                    .position(|(id, _)| id == before)
                    .ok_or_else(|| format!("beforeId not found: {before}"))?,
            ),
            None => None,
        };
        let (range, has_more) = page_window(total, limit, before_index);
        let window = items.drain(range).collect::<Vec<_>>();
        (
            window,
            total,
            has_more,
            lane.get_leaf_id().await.ok().flatten(),
        )
    };
    let first_id = window.first().map(|(id, _)| id.clone());
    let last_id = window.last().map(|(id, _)| id.clone());
    let messages = window
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    let pending_resume = lane.has_pending_resume().await;
    Ok(json!({
        "messages": messages,
        "total": total,
        "truncated": has_more,
        "limit": limit,
        "firstId": first_id,
        "lastId": last_id,
        "hasMore": has_more,
        "beforeId": before_id,
        "leafId": leaf_id,
        "pendingResume": pending_resume,
    }))
}

#[cfg(test)]
mod page_window_tests {
    use super::page_window;

    #[test]
    fn tail_is_kept_without_before_id() {
        // 12 items, limit 5 -> keep the last 5, more behind.
        assert_eq!(page_window(12, 5, None), (7..12, true));
        // Fewer items than the limit -> everything, nothing behind.
        assert_eq!(page_window(3, 5, None), (0..3, false));
    }

    #[test]
    fn before_id_opens_the_window_immediately_before_it() {
        // Page back from index 10 with limit 4 -> [6,10), more behind.
        assert_eq!(page_window(12, 4, Some(10)), (6..10, true));
        // Same, but reaching the very start -> no more behind.
        assert_eq!(page_window(12, 10, Some(10)), (0..10, false));
    }

    #[test]
    fn limit_larger_than_the_branch_never_underflows() {
        assert_eq!(page_window(5, 100, Some(2)), (0..2, false));
        assert_eq!(page_window(5, 100, None), (0..5, false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn summary_defaults_and_cursors_survive_rpc_envelope() {
        let parsed: MessageSummaryQuery = query(
            &json!({"type":"get_message_summaries", "id":"req", "beforeId":"u1", "leafId":"leaf"}),
        )
        .unwrap();
        assert_eq!(parsed.limit, 10);
        assert_eq!(parsed.role, "user");
        assert_eq!(parsed.before_id.as_deref(), Some("u1"));
        assert_eq!(parsed.leaf_id.as_deref(), Some("leaf"));
        assert!(query::<MessageSummaryQuery>(&json!({"limit":-1})).is_err());
        assert!(query::<MessageSummaryQuery>(&json!({"beforeID":"typo"})).is_err());
    }
    #[test]
    fn context_supports_each_cursor_without_silently_accepting_unknown_fields() {
        for cursor in ["anchorId", "beforeId", "afterId"] {
            let mut value = json!({"type":"get_message_window","id":1,"leafId":"snapshot"});
            value[cursor] = json!("u1");
            let parsed: MessageWindowQuery = query(&value).unwrap();
            assert_eq!(parsed.limit, 48);
            assert_eq!(parsed.leaf_id.as_deref(), Some("snapshot"));
        }
        assert!(query::<MessageWindowQuery>(&json!({"offset":999})).is_err());
    }
}
