//! Retention directives for provider-bound tool result content.
//!
//! The saved result and tool-call pairing remain intact. Projection temporarily
//! swaps only expired content while opening a provider request.

use rpi_ai::types::{Content, Message, StopReason, ToolResultMessage};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const DIRECTIVE: &str = "rpi.providerContext";
pub const EXPIRED_TOOL_RESULT_TEXT: &str = "[Tool result content expired.]";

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

/// Whether a successful result carries a provider-context directive candidate.
pub fn has_tool_result_context_directive(result: &ToolResultMessage) -> bool {
    directive(result).is_some()
}

#[derive(Default)]
struct ForgottenItems {
    all: bool,
    items: HashSet<String>,
}

impl ForgottenItems {
    fn insert(&mut self, item: Option<&str>) {
        if let Some(item) = item {
            self.items.insert(item.into());
        } else {
            self.all = true;
        }
    }

    fn matches(&self, items: &[&str]) -> bool {
        self.all || items.iter().any(|item| self.items.contains(*item))
    }
}

#[derive(Default)]
struct ForgottenGroup {
    all_targets: ForgottenItems,
    targets: HashMap<String, ForgottenItems>,
}

/// Shared reverse walk for a single provider input boundary. Visit assistant
/// messages and tool results from newest to oldest.
#[derive(Default)]
pub struct ToolResultContextRetention {
    turns: u8,
    forgotten: HashMap<String, ForgottenGroup>,
}

impl ToolResultContextRetention {
    pub const MAX_ADDITIONAL_TURNS: u8 = 20;

    pub fn counts_as_turn(reason: &StopReason) -> bool {
        !matches!(
            reason,
            StopReason::Aborted | StopReason::Error | StopReason::Pending
        )
    }

    pub fn observe_assistant(&mut self, reason: &StopReason) {
        self.advance_turns(u8::from(Self::counts_as_turn(reason)));
    }

    pub fn advance_turns(&mut self, turns: u8) {
        self.turns = self.turns.saturating_add(turns);
    }

    pub fn older_results_expired(&self) -> bool {
        self.turns > Self::MAX_ADDITIONAL_TURNS
    }

    /// Record a forget directive and report whether this result's body has expired.
    pub fn observe_result(&mut self, result: &ToolResultMessage) -> bool {
        let Some(value) = directive(result) else {
            return false;
        };
        match Directive::deserialize(value) {
            Ok(Directive::Forget {
                group,
                target,
                item,
            }) => {
                let group = self.forgotten.entry(group.into()).or_default();
                if let Some(target) = target {
                    group.targets.entry(target.into()).or_default().insert(item);
                } else {
                    group.all_targets.insert(item);
                }
                false
            }
            Ok(Directive::Retain {
                group,
                target,
                items,
                additional_turns,
            }) => {
                self.turns > additional_turns.min(Self::MAX_ADDITIONAL_TURNS)
                    || self.forgotten.get(group).is_some_and(|forgotten| {
                        forgotten.all_targets.matches(&items)
                            || forgotten
                                .targets
                                .get(target)
                                .is_some_and(|target| target.matches(&items))
                    })
            }
            Err(_) => false,
        }
    }
}

pub(crate) struct Projection(Vec<(usize, Vec<Content>, Option<serde_json::Value>)>);

impl Projection {
    pub(crate) fn apply(messages: &mut [Message]) -> Self {
        let mut retention = ToolResultContextRetention::default();
        let mut expire = Vec::new();
        for (index, message) in messages.iter().enumerate().rev() {
            match message {
                Message::Assistant(message) => retention.observe_assistant(&message.stop_reason),
                Message::ToolResult(result) => {
                    if retention.observe_result(result) {
                        expire.push(index);
                    }
                }
                _ => {}
            }
        }
        let mut original = Vec::with_capacity(expire.len());
        for index in expire {
            let Message::ToolResult(slot) = &mut messages[index] else {
                unreachable!("projection only selects tool results");
            };
            let result = std::sync::Arc::make_mut(slot);
            let replacement = vec![Content::text(EXPIRED_TOOL_RESULT_TEXT)];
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
            let Message::ToolResult(slot) = &mut messages[index] else {
                unreachable!("provider opening only borrows the messages");
            };
            let result = std::sync::Arc::make_mut(slot);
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
        Message::ToolResult(std::sync::Arc::new(ToolResultMessage {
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
        Message::Assistant(std::sync::Arc::new(AssistantMessage::terminal(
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
        assert_eq!(content(&subsequent[0]), EXPIRED_TOOL_RESULT_TEXT);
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
        assert_eq!(content(&messages[0]), EXPIRED_TOOL_RESULT_TEXT);
        assert_eq!(content(&messages[1]), "other");
        assert_eq!(content(&messages[3]), "forget");
        assert_eq!(content(&messages[4]), "new");
    }
}
