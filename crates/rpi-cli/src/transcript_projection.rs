//! Project stored transcript entries onto the message format shared by read APIs.

use rpi_harness::session::types::Entry;
use serde_json::{json, Value};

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

pub(crate) fn project_transcript(
    entries: Vec<Entry>,
    include_parent_ids: bool,
) -> Result<Vec<(String, Value)>, String> {
    let mut items = Vec::new();
    for entry in entries {
        if let Some(value) = project_entry(&entry, include_parent_ids)? {
            items.push((entry.id().to_string(), value));
        }
    }
    Ok(items)
}
