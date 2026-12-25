//! Protected message edits applied once before input admission.
use crate::AgentMessage;
use rpi_ai::types::Content;
use serde_json::Value;

/// Accept only text changes while preserving the complete message envelope.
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

/// Apply a validated replacement without round-tripping typed message metadata.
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
    let content = match message {
        AgentMessage::Custom(m) => &mut m.content,
        AgentMessage::User(m) => match &mut m.content {
            rpi_ai::types::UserContent::Text(text) => {
                *text = replacement["content"].as_str().unwrap().to_owned();
                return true;
            }
            rpi_ai::types::UserContent::Blocks(blocks) => blocks,
        },
        _ => return false,
    };
    for (i, block) in content.iter_mut().enumerate() {
        if let Content::Text(text) = block {
            if let Some(value) = replacement["content"][i]["text"].as_str() {
                text.text = value.to_owned();
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
