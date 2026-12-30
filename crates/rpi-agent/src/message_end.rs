//! Final text edits run once before the same message is handed to history,
//! MessageEnd observers and the durable settlement barrier.
use crate::{AgentLoopConfig, AgentMessage};
use rpi_ai::types::Content;
use serde_json::{json, Value};

/// Each handler sees the previous accepted edit. Protect the entire envelope,
/// including unknown fields, provider signatures and call ordinals.
pub fn valid_replacement(original: &Value, replacement: &Value) -> bool {
    if original["kind"] == "user" && original["content"].is_string() {
        let Some(text) = replacement["content"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        else {
            return false;
        };
        let mut expected = original.clone();
        expected["content"] = Value::String(text.into());
        return expected == *replacement;
    }
    let Some(before) = original["content"].as_array() else {
        return false;
    };
    let Some(after) = replacement["content"].as_array() else {
        return false;
    };
    if before.len() != after.len() {
        return false;
    }
    let mut expected = original.clone();
    for (i, (source, target)) in before.iter().zip(after).enumerate() {
        if source == target {
            continue;
        }
        if source["type"] != "text"
            || source.get("textSignature").is_some()
            || !target["text"].is_string()
            || (matches!(original["kind"].as_str(), Some("user" | "custom"))
                && target["text"].as_str().is_some_and(|v| v.trim().is_empty()))
        {
            return false;
        }
        expected["content"][i]["text"] = target["text"].clone();
    }
    expected == *replacement
}

pub(crate) async fn apply(config: &AgentLoopConfig, message: &mut AgentMessage) {
    if !matches!(
        message,
        AgentMessage::Assistant(_) | AgentMessage::ToolResult(_)
    ) {
        return;
    }
    let Some(hooks) = config
        .provider_hooks
        .as_ref()
        .filter(|h| h.has_execution_hook("message_end_edit"))
    else {
        return;
    };
    if config.signal.is_cancelled() {
        return;
    }
    let Ok(original) = serde_json::to_value(&*message) else {
        return;
    };
    let result = hooks
        .execution_hook(
            "message_end_edit",
            json!({"kind":"message_end","sessionId":config.session_id,"message":original}),
            config.signal.child_token(),
        )
        .await;
    if config.signal.is_cancelled() || !hooks.has_execution_hook("message_end_edit") {
        return;
    }
    let replacement = match result {
        Ok(None) => return,
        Ok(Some(value)) if valid_replacement(&original, &value) => value,
        _ => {
            tracing::warn!("ignored failed or invalid message_end edit");
            return;
        }
    };
    edit_content(message, &replacement);
}

/// Apply the same protected-field check at input admission. Queue delivery
/// and recovery use the already admitted value without calling the hook again.
pub fn edit_input(message: &mut AgentMessage, replacement: &Value) -> bool {
    if !matches!(message, AgentMessage::User(_) | AgentMessage::Custom(_)) {
        return false;
    }
    let Ok(original) = serde_json::to_value(&*message) else {
        return false;
    };
    if !valid_replacement(&original, replacement) {
        return false;
    }
    edit_content(message, replacement);
    true
}

fn edit_content(message: &mut AgentMessage, replacement: &Value) {
    let content = match message {
        AgentMessage::ToolResult(m) => &mut std::sync::Arc::make_mut(m).content,
        AgentMessage::Assistant(m) => &mut std::sync::Arc::make_mut(m).content,
        AgentMessage::Custom(m) => &mut m.content,
        AgentMessage::User(m) => match &mut m.content {
            rpi_ai::types::UserContent::Text(text) => {
                if let Some(value) = replacement["content"].as_str() {
                    *text = value.to_owned();
                }
                return;
            }
            rpi_ai::types::UserContent::Blocks(blocks) => blocks,
        },
    };
    // Edit only text in the original typed value. A JSON round trip can turn
    // Some(null) into None and discard private provider metadata.
    for (i, block) in content.iter_mut().enumerate() {
        if let Content::Text(text) = block {
            if let Some(value) = replacement["content"][i]["text"].as_str() {
                text.text = value.to_owned();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_cannot_change_protected_fields() {
        let original = json!({"kind":"user","role":"user","content":"old","timestamp":1});
        let mut good = original.clone();
        good["content"] = json!("new");
        assert!(valid_replacement(&original, &good));
        good["timestamp"] = json!(2);
        assert!(!valid_replacement(&original, &good));
    }

    #[test]
    fn custom_text_edit_preserves_non_text_blocks() {
        let original = json!({"kind":"custom","role":"custom","content":[{"type":"text","text":"old"},{"type":"image","data":"x"}],"data":{},"timestamp":1});
        let mut good = original.clone();
        good["content"][0]["text"] = json!("new");
        assert!(valid_replacement(&original, &good));
        good["content"][1]["data"] = json!("y");
        assert!(!valid_replacement(&original, &good));
    }

    #[test]
    fn edits_cannot_change_signatures_call_slots_or_accounting() {
        let original = json!({"kind":"assistant","role":"assistant","usage":{"input":7},"stopReason":"tooluse","content":[
            {"type":"text","text":"original"}, {"type":"text","text":"signed","textSignature":"id"},
            {"type":"toolCall","id":"c","name":"echo","arguments":{"text":"original"}}
        ]});
        let mut good = original.clone();
        good["content"][0]["text"] = json!("edited");
        assert!(valid_replacement(&original, &good));
        for pointer in [
            "/content/1/text",
            "/content/2/name",
            "/content/2/arguments/text",
            "/content/2/id",
            "/content/0/type",
            "/role",
            "/kind",
            "/stopReason",
            "/usage/input",
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(pointer).unwrap() = json!("forged");
            assert!(!valid_replacement(&original, &bad), "{pointer}");
        }
        let mut moved = good.clone();
        moved["content"].as_array_mut().unwrap().swap(0, 2);
        assert!(!valid_replacement(&original, &moved));
        let original = json!({"kind":"tool_result","role":"toolResult","toolName":"echo","toolCallId":"c","isError":true,"details":{"structuredContent":null},"content":[{"type":"text","text":"result"}]});
        for field in [
            "toolName",
            "toolCallId",
            "usage",
            "isError",
            "details",
            "addedToolNames",
            "structuredContent",
        ] {
            let mut bad = original.clone();
            bad[field] = json!(false);
            assert!(!valid_replacement(&original, &bad), "{field}");
        }
    }
}
