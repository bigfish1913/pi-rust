//! Append-only model context edits. The stored source messages remain unchanged.
use super::types::{Entry, ProvisionedKind};
use rpi_agent::AgentMessage;
use rpi_ai::types::{Content, UserContent};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(crate) const TYPE: &str = "rpi.context.edit.v1";
// Older hosts allowed arbitrary custom records of this type. Only apply
// decisions bound to their host-assigned entry ID.
pub(crate) fn is_edit(entry: &Entry) -> bool {
    matches!(entry, Entry::Custom(c) if c.custom_type == TYPE
        && c.data.as_ref().is_some_and(|data| data["editId"] == c.base.id))
}

/// An assistant measured after the last edit already saw the new projection.
pub(crate) fn invalidates_usage<'a>(newest_first: impl Iterator<Item = &'a Entry>) -> bool {
    for entry in newest_first {
        if is_edit(entry) {
            return true;
        }
        if matches!(entry, Entry::Compaction(_)) {
            break;
        }
        if let Some(AgentMessage::Assistant(a)) = entry.as_message() {
            if !matches!(
                a.stop_reason,
                rpi_ai::StopReason::Deferred
                    | rpi_ai::StopReason::Aborted
                    | rpi_ai::StopReason::Error
            ) && a.usage.context_tokens() > 0
            {
                break;
            }
        }
    }
    false
}

/// Tool calls, signed blocks and execution metadata are immutable. A result's
/// text can be replaced, but dropping only the result would break the pair.
fn editable(message: &AgentMessage, replacement: &Value) -> bool {
    if !replacement.is_null()
        && !replacement
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.len() <= 64 * 1024)
    {
        return false;
    }
    let text_only = |blocks: &[Content]| {
        blocks
            .iter()
            .all(|b| matches!(b, Content::Text(t) if t.text_signature.is_none()))
    };
    match message {
        AgentMessage::User(user) => match &user.content {
            UserContent::Text(_) => true,
            UserContent::Blocks(items) => text_only(items),
        },
        AgentMessage::Assistant(a) => {
            a.stop_reason != rpi_ai::StopReason::Deferred && text_only(&a.content)
        }
        AgentMessage::ToolResult(t) => !replacement.is_null() && text_only(&t.content),
        AgentMessage::Custom(c) => {
            crate::messages::custom_data(message).is_some_and(|data| {
                !data.custom_type.starts_with("rpi.")
                    && !matches!(data.custom_type.as_str(), "runBudget" | "runResume")
            }) && text_only(&c.content)
        }
    }
}

pub(crate) fn draft(
    path: &[Entry],
    target: &str,
    replacement: Value,
    edit_id: &str,
) -> Option<ProvisionedKind> {
    let text = if replacement.is_null() {
        Value::Null
    } else {
        let object = replacement.as_object().filter(|o| o.len() == 1)?;
        let content: UserContent = serde_json::from_value(object.get("content")?.clone()).ok()?;
        if serde_json::to_value(&content).ok()? != object["content"] {
            return None;
        }
        match content {
            UserContent::Text(text) => Value::String(text),
            UserContent::Blocks(items)
                if items
                    .iter()
                    .all(|b| matches!(b, Content::Text(t) if t.text_signature.is_none())) =>
            {
                Value::String(Content::text_only(&items, "\n"))
            }
            _ => return None,
        }
    };
    let message = path
        .iter()
        .rev()
        .take_while(|e| !matches!(e, Entry::Compaction(_)))
        .find(|e| e.id() == target)?
        .as_message()?;
    if !editable(message, &text) {
        return None;
    }
    Some(ProvisionedKind::Custom {
        custom_type: TYPE.into(),
        data: Some(json!({"editId":edit_id,"targetId":target,"text":text})),
    })
}

/// Only a later edit on this branch and after the last compaction can apply.
pub(crate) fn project(entries: &mut Vec<Entry>) {
    let start = entries
        .iter()
        .rposition(|e| matches!(e, Entry::Compaction(_)))
        .unwrap_or(0);
    let mut edits = HashMap::new();
    for entry in &entries[start..] {
        if let Entry::Custom(c) = entry {
            if !is_edit(entry) {
                continue;
            }
            let Some(data) = &c.data else { continue };
            if let (Some(id), Some(text)) = (data["targetId"].as_str(), data.get("text")) {
                edits.insert(id.to_owned(), (c.base.seq, text.clone()));
            }
        }
    }
    entries.retain_mut(|entry| {
        if is_edit(entry) {
            return false;
        }
        let Entry::Message(m) = entry else {
            return true;
        };
        let Some((seq, text)) = edits.get(&m.base.id) else {
            return true;
        };
        if *seq <= m.base.seq || !editable(&m.message, text) {
            return true;
        }
        let Some(text) = text.as_str() else {
            return false;
        };
        let block = || vec![Content::text(text)];
        match &mut m.message {
            AgentMessage::User(u) => u.content = UserContent::Text(text.to_owned()),
            AgentMessage::Assistant(a) => std::sync::Arc::make_mut(a).content = block(),
            AgentMessage::ToolResult(t) => std::sync::Arc::make_mut(t).content = block(),
            AgentMessage::Custom(c) => c.content = block(),
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        context::{
            build_session_context, build_session_context_from_borrowed, build_session_context_owned,
        },
        types::{provisioned_into_entry, ProvisionedEntry},
    };
    use rpi_ai::types::UserMessage;
    fn row(id: &str, seq: u64, kind: ProvisionedKind) -> Entry {
        provisioned_into_entry(
            ProvisionedEntry {
                id: id.into(),
                kind,
            },
            seq,
            None,
            0,
        )
    }
    fn prompt() -> Entry {
        row(
            "source",
            1,
            ProvisionedKind::Message {
                message: UserMessage::new("original", 1).into(),
                terminate: None,
            },
        )
    }
    #[test]
    fn edits_follow_their_branch_leave_sources_untouched_and_expire_at_compaction() {
        let original = prompt();
        let edit = draft(
            std::slice::from_ref(&original),
            "source",
            json!({"content":"edited"}),
            "edit",
        )
        .unwrap();
        let mut branch = vec![original.clone(), row("edit", 2, edit)];
        let messages = build_session_context(&branch, &Default::default()).messages;
        assert!(serde_json::to_string(&messages).unwrap().contains("edited"));
        assert_eq!(
            messages,
            build_session_context_from_borrowed(&branch.iter().collect::<Vec<_>>()).messages
        );
        assert_eq!(
            messages,
            build_session_context_owned(branch.clone(), &Default::default()).messages
        );
        let sibling = build_session_context(&branch[..1], &Default::default());
        assert!(serde_json::to_string(&sibling.messages)
            .unwrap()
            .contains("original"));
        assert_eq!(original, branch[0]);
        let omit = draft(&branch, "source", Value::Null, "omit").unwrap();
        branch.push(row("omit", 3, omit));
        assert!(build_session_context(&branch, &Default::default())
            .messages
            .is_empty());
        branch.push(row(
            "cut",
            4,
            ProvisionedKind::Compaction {
                summary: "summary".into(),
                retained_tail: Vec::new(),
                tokens_before: 10,
                details: None,
                usage: None,
            },
        ));
        assert!(draft(&branch, "source", Value::Null, "omit").is_none());
        assert!(draft(&branch, "other", Value::Null, "omit").is_none());
    }
    #[tokio::test]
    async fn generic_append_cannot_author_context_mutations() {
        let h = crate::agent_harness::AgentHarness::create(Default::default())
            .await
            .unwrap();
        assert!(h
            .append_custom_entry(TYPE, Some(json!({"targetId":"a","text":null})))
            .await
            .is_err());
        assert!(h.session().append_custom_entry(TYPE, None).await.is_err());
    }
    #[test]
    fn projected_edits_do_not_mint_new_tool_calls_or_change_their_arguments() {
        let mut assistant = rpi_ai::AssistantMessage::empty(rpi_ai::Api::Faux, "mock", "m", 0);
        assistant
            .content
            .push(Content::tool_call("a", "write", json!({})));
        let branch = vec![row(
            "bot",
            1,
            ProvisionedKind::Message {
                message: assistant.into(),
                terminate: None,
            },
        )];
        assert!(draft(&branch, "bot", Value::Null, "omit").is_none());
        assert!(draft(&branch, "bot", json!({"content":"replace"}), "edit").is_none());
        assert!(draft(
            &[prompt()],
            "source",
            json!({"content":[{"type":"toolCall","id":"new","name":"write","arguments":{}}]}),
            "edit"
        )
        .is_none());
    }

    #[test]
    fn legacy_custom_data_does_not_author_an_edit() {
        for data in [
            json!({"targetId":"source","text":null}),
            json!({"editId":"other","targetId":"source","text":"edited"}),
        ] {
            let mut path = vec![
                prompt(),
                row(
                    "legacy",
                    2,
                    ProvisionedKind::Custom {
                        custom_type: TYPE.into(),
                        data: Some(data),
                    },
                ),
            ];
            project(&mut path);
            assert_eq!(path[0], prompt());
            assert_eq!(path.len(), 2);
        }
    }

    #[test]
    fn signed_text_notices_and_tool_result_pairing_are_protected() {
        let signed = UserMessage::new(
            UserContent::Blocks(
                serde_json::from_value(
                    json!([{"type":"text","text":"signed","textSignature":"s"}]),
                )
                .unwrap(),
            ),
            1,
        );
        assert!(!editable(&signed.into(), &Value::Null));
        for name in ["rpi.internal", "runResume", "runBudget"] {
            let message = crate::messages::create_custom_message(
                name,
                UserContent::Text("notice".into()),
                false,
                None,
                1,
            );
            assert!(!editable(&message, &json!("changed")));
        }
        let result = AgentMessage::ToolResult(std::sync::Arc::new(rpi_ai::types::ToolResultMessage {
            role: rpi_ai::types::ToolResultRole,
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            content: vec![Content::text("out")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 3,
        }));
        assert!(!editable(&result, &Value::Null));
        assert!(editable(&result, &json!("new output")));
    }
}
