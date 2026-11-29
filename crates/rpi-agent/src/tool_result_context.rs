//! Retention directives for provider-bound tool result content.
//!
//! The saved result and tool-call pairing remain intact. Projection temporarily
//! swaps only expired content while opening a provider request.

use rpi_ai::types::{Content, Message, StopReason, ToolResultMessage};
use serde::Deserialize;
use std::collections::HashSet;

const DIRECTIVE: &str = "rpi.providerContext";
const EXPIRED: &str = "[Tool result content expired.]";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum Directive<'a> {
    Retain {
        group: &'a str,
        target: &'a str,
        #[serde(borrow)]
        items: Vec<&'a str>,
        #[serde(rename = "additionalTurns")]
        additional_turns: u8,
    },
    Forget {
        group: &'a str,
        target: Option<&'a str>,
        item: Option<&'a str>,
    },
}

fn directive(result: &ToolResultMessage) -> Option<&serde_json::Value> {
    if result.is_error {
        return None;
    }
    result.details.as_ref()?.get(DIRECTIVE)
}

pub(crate) fn has_directive(message: &Message) -> bool {
    matches!(message, Message::ToolResult(result) if directive(result).is_some())
}

/// Transient tool data should not become permanent through a transcript summary.
pub fn is_transient_tool_result(result: &ToolResultMessage) -> bool {
    directive(result)
        .is_some_and(|value| matches!(Directive::deserialize(value), Ok(Directive::Retain { .. })))
}

pub(crate) struct Projection(Vec<(usize, Vec<Content>, Option<serde_json::Value>)>);

impl Projection {
    pub(crate) fn apply(messages: &mut [Message]) -> Self {
        let mut turns = 0u8;
        let mut forget = HashSet::new();
        let mut expire = Vec::new();
        for (index, message) in messages.iter().enumerate().rev() {
            match message {
                Message::Assistant(message)
                    if !matches!(
                        message.stop_reason,
                        StopReason::Aborted | StopReason::Error | StopReason::Pending
                    ) =>
                {
                    turns = turns.saturating_add(1);
                }
                Message::ToolResult(result) => {
                    let Some(value) = directive(result) else {
                        continue;
                    };
                    let Ok(directive) = Directive::deserialize(value) else {
                        continue;
                    };
                    match directive {
                        Directive::Forget {
                            group,
                            target,
                            item,
                        } => {
                            forget.insert((group, target, item));
                        }
                        Directive::Retain {
                            group,
                            target,
                            items,
                            additional_turns,
                        } => {
                            let forgotten = [Some(target), None].iter().any(|target| {
                                forget.contains(&(group, *target, None))
                                    || items
                                        .iter()
                                        .any(|item| forget.contains(&(group, *target, Some(*item))))
                            });
                            if turns > additional_turns.min(20) || forgotten {
                                expire.push(index);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let mut original = Vec::with_capacity(expire.len());
        for index in expire {
            let Message::ToolResult(result) = &mut messages[index] else {
                unreachable!("projection only selects tool results");
            };
            let replacement = vec![Content::text(EXPIRED)];
            original.push((
                index,
                std::mem::replace(&mut result.content, replacement),
                result.details.take(),
            ));
        }
        Self(original)
    }

    pub(crate) fn restore(self, messages: &mut [Message]) {
        for (index, content, details) in self.0 {
            let Message::ToolResult(result) = &mut messages[index] else {
                unreachable!("provider opening only borrows the messages");
            };
            result.content = content;
            result.details = details;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{Api, AssistantMessage, ToolResultRole};
    use serde_json::{json, Value};

    fn tool(id: &str, details: Value) -> Message {
        Message::ToolResult(Box::new(ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: id.into(),
            tool_name: "fixture".into(),
            content: vec![Content::text(id)],
            details: Some(json!({DIRECTIVE: details})),
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 0,
        }))
    }

    fn completed() -> Message {
        Message::Assistant(Box::new(AssistantMessage::terminal(
            Api::OpenaiCompletions,
            "fixture",
            "fixture",
            StopReason::Stop,
            "",
            0,
        )))
    }

    fn content(message: &Message) -> String {
        let Message::ToolResult(result) = message else {
            panic!("expected tool result")
        };
        Content::text_only(&result.content, "")
    }

    #[test]
    fn result_is_available_for_first_request_then_expires_from_the_projection_only() {
        let result = tool(
            "schema",
            json!({
                "action":"retain","group":"catalog","target":"db","items":["lookup"],"additionalTurns":0
            }),
        );
        let first = &mut [result.clone()];
        Projection::apply(first).restore(first);
        assert_eq!(content(&first[0]), "schema");

        let subsequent = &mut [result, completed()];
        let projection = Projection::apply(subsequent);
        assert_eq!(content(&subsequent[0]), EXPIRED);
        let Message::ToolResult(expired) = &subsequent[0] else {
            unreachable!()
        };
        assert_eq!(expired.tool_call_id, "schema");
        assert!(expired.details.is_none());
        projection.restore(subsequent);
        assert_eq!(content(&subsequent[0]), "schema");
    }

    #[test]
    fn forget_matches_only_earlier_results_from_the_named_target() {
        let retained = |target| {
            json!({
                "action":"retain","group":"catalog","target":target,"items":["lookup"],"additionalTurns":20
            })
        };
        let messages = &mut [
            tool("old", retained("db")),
            tool("other", retained("other")),
            completed(),
            tool(
                "forget",
                json!({"action":"forget","group":"catalog","target":"db","item":"lookup"}),
            ),
            tool("new", retained("db")),
        ];
        Projection::apply(messages);
        assert_eq!(content(&messages[0]), EXPIRED);
        assert_eq!(content(&messages[1]), "other");
        assert_eq!(content(&messages[3]), "forget");
        assert_eq!(content(&messages[4]), "new");
    }
}
