//! Bounded metadata for the main lane's native session tree.

use rpi_agent::AgentMessage;
use rpi_ai::{types::UserContent, Content};
use rpi_harness::{
    agent_harness::AgentHarness,
    session::types::{Entry, EntryCursor, EntryOrder, EntryQuery},
};
use serde_json::{json, Value};

pub(crate) async fn page(harness: &AgentHarness, request: &Value) -> Result<Value, String> {
    let limit = request["limit"].as_u64().unwrap_or(12).clamp(1, 40) as usize;
    let cursor = request["beforeSeq"]
        .as_u64()
        .map(|after_seq| EntryCursor { after_seq });
    let view = harness.session().view("main");
    let leaf = view
        .get_leaf_id()
        .await
        .map_err(|error| error.to_string())?;
    let entries = view
        .find_entries(&EntryQuery {
            order: Some(EntryOrder::NewestFirst),
            limit: Some(limit + 1),
            cursor,
            exclude_tool_program_bodies: true,
            ..Default::default()
        })
        .await
        .map_err(|error| error.to_string())?;
    let next = (entries.len() > limit).then(|| entries[limit - 1].seq());
    let rows = entries
        .iter()
        .take(limit)
        .map(|entry| {
            json!({"id":entry.id(),"parentId":entry.parent_id(),"seq":entry.seq(),
            "kind":entry.entry_type(),"preview":preview(entry)})
        })
        .collect::<Vec<_>>();
    Ok(json!({"entries":rows,"leafId":leaf,"nextBeforeSeq":next}))
}

fn preview(entry: &Entry) -> Option<String> {
    let AgentMessage::User(user) = entry.as_message()? else {
        return None;
    };
    let text = match &user.content {
        UserContent::Text(text) => Some(text.as_str()),
        UserContent::Blocks(blocks) => blocks.iter().find_map(|content| match content {
            Content::Text(text) if !text.text.is_empty() => Some(text.text.as_str()),
            _ => None,
        }),
    };
    text.map(|text| {
        text.trim_start()
            .chars()
            .take(60)
            .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
            .collect()
    })
}
