//! Estimate provider-visible bytes separately from token usage. A measured
//! token anchor says nothing about the base64 still present in older messages.

pub(super) use rpi_ai::request_budget::json_bytes;
use std::sync::Arc;

use rpi_agent::{
    message::AgentMessage, AgentTool, ToolResultContextRetention, EXPIRED_TOOL_RESULT_TEXT,
};
use rpi_ai::types::{Content, UserContent};

use super::{should_compact, CompactionSettings};
use crate::messages::{
    self, BASH_EXECUTION_ROLE, BRANCH_SUMMARY_ROLE, COMPACTION_SUMMARY_ROLE, CUSTOM_ROLE,
};

fn blocks_bytes(blocks: &[Content]) -> usize {
    blocks.iter().fold(0usize, |total, block| {
        // Base64 needs no JSON escapes. Avoid scanning every image on each turn.
        let bytes = match block {
            Content::Image(image) => image
                .data
                .len()
                .saturating_add(json_bytes(&image.mime_type))
                .saturating_add(48),
            _ => json_bytes(block),
        };
        total.saturating_add(bytes).saturating_add(1)
    })
}

/// Visit in reverse chronological order, just like the provider's projection.
/// Count content and approximate role framing, excluding local details and usage.
pub(super) fn message_bytes(
    message: &AgentMessage,
    retention: &mut ToolResultContextRetention,
) -> usize {
    let body = match message {
        AgentMessage::User(user) => match &user.content {
            UserContent::Text(text) => json_bytes(text),
            UserContent::Blocks(blocks) => blocks_bytes(blocks),
        },
        AgentMessage::Assistant(assistant) => {
            retention.observe_assistant(&assistant.stop_reason);
            blocks_bytes(&assistant.content)
        }
        AgentMessage::ToolResult(result) => {
            let content = if retention.observe_result(result) {
                EXPIRED_TOOL_RESULT_TEXT.len() + 32
            } else {
                blocks_bytes(&result.content)
            };
            content
                .saturating_add(json_bytes(&result.tool_call_id))
                .saturating_add(json_bytes(&result.tool_name))
        }
        AgentMessage::Custom(custom) => match custom.role.as_str() {
            CUSTOM_ROLE => blocks_bytes(&custom.content),
            BASH_EXECUTION_ROLE | BRANCH_SUMMARY_ROLE | COMPACTION_SUMMARY_ROLE => {
                // Use the same wrappers and bash exclusion rule as the provider.
                return messages::convert_to_llm_incremental(std::slice::from_ref(message))
                    .first()
                    .map_or(0, json_bytes);
            }
            _ => return 0,
        },
    };
    body.saturating_add(48)
}

pub(crate) fn should_compact_request(
    messages: &[AgentMessage],
    system_prompt: &str,
    tools: &[Arc<dyn AgentTool>],
    tokens: i64,
    window: i64,
    settings: &CompactionSettings,
    max_bytes: usize,
) -> bool {
    if !settings.enabled {
        return false;
    }
    if window > 0 && should_compact(tokens, window, settings) {
        return true;
    }

    // No legal cut can shrink a lone current request. Leave it intact for the
    // request guard instead of asking the model to summarize empty history.
    if matches!(messages, [AgentMessage::User(_)]) {
        return false;
    }

    // Leave 20% for provider-specific serialization and the next response.
    let threshold = max_bytes - max_bytes / 5;
    let mut bytes = tools.iter().fold(json_bytes(system_prompt), |size, tool| {
        size.saturating_add(json_bytes(tool.schema()))
    });
    let mut retention = ToolResultContextRetention::default();
    messages.iter().rev().any(|message| {
        bytes = bytes.saturating_add(message_bytes(message, &mut retention));
        bytes >= threshold
    })
}

/// Append both ends of a section when it won't fit. Measure the escaped JSON
/// string contents, since raw UTF-8 length can underestimate them sixfold.
pub(super) fn push_excerpt(out: &mut String, text: &str, encoded: usize, budget: usize) {
    const OMITTED: &str = " [... omitted ...] ";
    if encoded <= budget {
        out.push_str(text);
        return;
    }
    let Some(available) = budget.checked_sub(OMITTED.len()) else {
        return;
    };
    fn fitting_bytes(chars: impl Iterator<Item = char>, mut remaining: usize) -> usize {
        let mut len = 0;
        for ch in chars {
            let cost = match ch {
                '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
                '\x00'..='\x1f' => 6,
                _ => ch.len_utf8(),
            };
            if cost > remaining {
                break;
            }
            remaining -= cost;
            len += ch.len_utf8();
        }
        len
    }
    let head = fitting_bytes(text.chars(), available / 2);
    let tail = fitting_bytes(text.chars().rev(), available - available / 2);
    out.push_str(&text[..head]);
    out.push_str(OMITTED);
    out.push_str(&text[text.len() - tail..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{
        Api, AssistantMessage, ImageContent, ToolResultMessage, ToolResultRole, UserMessage,
    };

    fn image(size: usize) -> Content {
        Content::Image(ImageContent {
            kind: Default::default(),
            data: "A".repeat(size).into(),
            mime_type: "image/png".into(),
        })
    }

    #[test]
    fn byte_pressure_is_independent_of_token_anchors_and_window() {
        let mut assistant = AssistantMessage::empty(Api::Faux, "p", "m", 1);
        assistant.usage.input = 42;
        let history = |size| {
            vec![
                AgentMessage::User(UserMessage::new(UserContent::Blocks(vec![image(size)]), 0)),
                AgentMessage::Assistant(Box::new(assistant.clone())),
                AgentMessage::User(UserMessage::new("next", 2)),
            ]
        };
        let settings = CompactionSettings::default();
        let small = history(128);
        let large = history(8192);
        let tokens = crate::compaction::estimate_context_tokens(&large).tokens;
        assert_eq!(
            tokens,
            crate::compaction::estimate_context_tokens(&small).tokens
        );
        let triggered = |messages: &[AgentMessage], tokens, window, enabled| {
            should_compact_request(
                messages,
                "",
                &[],
                tokens,
                window,
                &CompactionSettings {
                    enabled,
                    ..settings
                },
                10_240,
            )
        };
        assert!(!triggered(&small, tokens, 0, true));
        assert!(!triggered(&large[..1], tokens, 0, true));
        for window in [0, 128_000] {
            assert!(triggered(&large, tokens, window, true));
        }
        assert!(triggered(&small, 128_000, 128_000, true));
        assert!(!triggered(&large, 128_000, 128_000, false));
    }

    #[test]
    fn tool_image_counts_until_expired_and_ignores_local_details() {
        let mut messages = vec![AgentMessage::ToolResult(Box::new(ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: "c".into(),
            tool_name: "read".into(),
            content: vec![image(4096)],
            details: Some(
                serde_json::json!({"local": "X".repeat(8192), "rpi.providerContext": {
                    "action": "retain", "group": "read", "target": "file", "items": ["one"], "additionalTurns": 0
                }}),
            ),
            usage: None,
            added_tool_names: vec![],
            is_error: false,
            timestamp: 1,
        }))];
        let triggered = |messages: &[AgentMessage]| {
            should_compact_request(
                messages,
                "",
                &[],
                0,
                0,
                &CompactionSettings::default(),
                5000,
            )
        };
        assert!(triggered(&messages));
        let mut reply = AssistantMessage::empty(Api::Faux, "p", "m", 2);
        reply.stop_reason = rpi_ai::types::StopReason::Stop;
        messages.push(AgentMessage::Assistant(Box::new(reply)));
        assert!(!triggered(&messages));
    }
}
