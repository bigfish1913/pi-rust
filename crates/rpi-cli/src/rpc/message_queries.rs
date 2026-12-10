//! Optional bounded branch transcript reads, independent of UI/HTTP formats.
use rpi_harness::agent_harness::AgentHarness;
use rpi_harness::session::types::{Entry, MessageSummaryQuery, MessageWindowQuery};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
fn request_body(msg: &Value) -> Result<serde_json::Map<String, Value>, String> {
    let mut body = msg.as_object().ok_or("query must be an object")?.clone();
    body.remove("type");
    body.remove("id");
    Ok(body)
}

pub(crate) fn include_parent_ids(msg: &Value) -> Result<bool, String> {
    match msg.get("includeParentIds") {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "includeParentIds must be a boolean".to_string()),
    }
}

fn query<T: DeserializeOwned>(msg: &Value) -> Result<T, String> {
    serde_json::from_value(Value::Object(request_body(msg)?)).map_err(|error| error.to_string())
}

pub(crate) fn project_entry(
    entry: &Entry,
    include_parent_ids: bool,
) -> Result<Option<Value>, String> {
    let mut value = match entry {
        Entry::Message(message) => {
            serde_json::to_value(&message.message).map_err(|error| error.to_string())?
        }
        Entry::Compaction(compaction) => json!({
            "role":"compaction", "tokensBefore":compaction.tokens_before,
            "retainedMessages":compaction.retained_tail.len(), "timestamp":compaction.base.timestamp
        }),
        _ => return Ok(None),
    };
    value["entryId"] = json!(entry.id());
    if include_parent_ids {
        value["parentId"] = json!(entry.parent_id());
    }
    Ok(Some(value))
}
/// Page the active branch by physical sequence. A continuation may cross
/// internal entries, which are never copied into a display row.
pub(crate) async fn display_page(
    harness: &AgentHarness,
    msg: &Value,
    session: Option<&crate::session::ExtensionSessionCell>,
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
        return Ok(
            json!({"message":entries.first().map(|entry|display_row(entry,session)).transpose()?.flatten()}),
        );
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
    let more = entries.len() > limit;
    let first = entries
        .iter()
        .take(limit)
        .last()
        .map(|entry| entry.seq().to_string());
    let mut rows = Vec::new();
    for entry in entries.iter().take(limit).rev() {
        if let Some(row) = display_row(entry, session)? {
            rows.push(row);
        }
    }
    Ok(
        json!({"messages":rows,"firstId":first,"hasMore":more,"leafId":leaf,"pendingResume":harness.lane("main").has_pending_resume().await}),
    )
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
    let include_parent_ids = include_parent_ids(msg)?;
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
