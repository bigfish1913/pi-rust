//! Apply host-validated draft entries after the final attempt and before RunEnd.
use super::*;
use crate::session::context::{build_context_entries, session_entry_to_context_messages};
use serde_json::{json, Value};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    entries: Option<Vec<Value>>,
    #[serde(rename = "continue")]
    resume: Option<bool>,
}
#[derive(serde::Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Draft {
    Custom {
        custom_type: String,
        data: Option<Value>,
    },
    CustomMessage {
        custom_type: String,
        content: UserContent,
        display: bool,
        details: Option<Value>,
    },
}
fn validate(drafts: &[Value]) -> Option<Vec<ProvisionedKind>> {
    if drafts.len() > 32 {
        return None;
    }
    drafts.iter().map(validate_entry).collect()
}
fn validate_entry(value: &Value) -> Option<ProvisionedKind> {
    let draft: Draft = serde_json::from_value(value.clone()).ok()?;
    let name = match &draft {
        Draft::Custom { custom_type, .. } | Draft::CustomMessage { custom_type, .. } => custom_type,
    };
    if name.trim().is_empty()
        || name.len() > 128
        || name.starts_with("rpi.")
        || crate::durable::reserved_control_type(name)
        || crate::session::types::is_tool_program_body_type(name)
    {
        return None;
    }
    match draft {
        Draft::Custom { custom_type, data } => Some(ProvisionedKind::Custom { custom_type, data }),
        Draft::CustomMessage {
            custom_type,
            content,
            display,
            details,
        } => {
            let valid=match &content{
                UserContent::Text(s)=>!s.trim().is_empty(),
                UserContent::Blocks(blocks)=>!blocks.is_empty() && blocks.iter().all(|b|matches!(b,Content::Text(t) if !t.text.trim().is_empty() && t.text_signature.is_none())),
            };
            valid.then(|| ProvisionedKind::Message {
                message: crate::messages::create_custom_message(
                    custom_type,
                    content,
                    display,
                    details,
                    now_ms(),
                ),
                terminate: None,
            })
        }
    }
}

impl AgentHarness {
    fn boundary_pending(&self) -> Vec<AgentMessage> {
        let inner = self.inner.lock().unwrap();
        let mut pending = Vec::new();
        for queue in [&inner.steering_queue, &inner.follow_up_queue] {
            let queue = queue.lock().unwrap();
            pending.extend(
                queue
                    .pending
                    .iter()
                    .filter(|item| {
                        item.lane == self.lane && !queue.reserved.contains(&item.entry_id)
                    })
                    .map(|item| item.message.clone()),
            );
        }
        pending
    }
    pub(super) async fn before_settle(
        &self,
        run_id: &str,
        options: &SessionContextBuildOptions,
        outcome: &str,
        signal: &CancellationToken,
        allow_continue: bool,
    ) -> HarnessResult<Option<Vec<AgentMessage>>> {
        let binding = self.session.binding_id();
        let gate = self.message_writes.lock().await;
        let mut path = self.branch_path_oldest_first(Some("compaction")).await?;
        let leaf = self
            .view()
            .get_leaf_id()
            .await
            .map_err(session_to_harness_err)?;
        drop(gate);
        let original_len = path.len();
        let mut entries = Vec::<Value>::new();
        let mut staged = Vec::<ProvisionedEntry>::new();
        let mut resume = false;
        let mut more = true;
        let mut context = Vec::new();
        let mut runnable = false;
        for index in 0..=32 {
            if signal.is_cancelled() {
                return Ok(None);
            }
            let projected = build_context_entries(&path, options);
            let mut sources = Vec::new();
            context.clear();
            for (i, entry) in projected.iter().enumerate() {
                let messages = session_entry_to_context_messages(entry, i, &projected, options);
                if !messages.is_empty() {
                    sources.push(json!({"sourceEntry":{"id":entry.base().id,"type":entry.base().entry_type},"messages":messages}));
                }
                context.extend(messages);
            }
            let llm = harness_convert_to_llm(context.clone());
            runnable =
                allow_continue && matches!(llm.last(), Some(rpi_ai::types::Message::User(_)));
            if !more || index == 32 {
                break;
            }
            let event = json!({
                "kind":"agent_before_settle", "runId":run_id, "handlerIndex":index,
                "outcome":outcome, "entries":entries, "continue":resume,
                "context":{
                    "contextEntries":sources, "contextMessages":context, "llmMessages":llm,
                    "pendingMessages":self.boundary_pending(), "canContinue":runnable
                }
            });
            let decision = self
                .check_operation("agent_before_settle", event, signal.clone())
                .await;
            let Ok(Some(value)) = decision else {
                return Ok(None);
            };
            more = value["more"] == true;
            let Ok(patch) = serde_json::from_value::<Patch>(value["patch"].clone()) else {
                continue;
            };
            if let Some(drafts) = patch.entries {
                let Some(kinds) = validate(&drafts) else {
                    continue;
                };
                entries = drafts;
                path.truncate(original_len);
                staged.clear();
                for kind in kinds {
                    let provisioned = ProvisionedEntry {
                        id: self.next_entry_id(),
                        kind,
                    };
                    let parent = path.last().map(|e| e.base().id.clone());
                    let seq = path.last().map_or(1, |e| e.base().seq.saturating_add(1));
                    path.push(crate::session::types::provisioned_into_entry(
                        provisioned.clone(),
                        seq,
                        parent,
                        now_ms(),
                    ));
                    staged.push(provisioned);
                }
            }
            if let Some(next) = patch.resume {
                resume = next;
            }
        }
        let gate = self.message_writes.lock().await;
        if signal.is_cancelled()
            || self.session.binding_id() != binding
            || self
                .view()
                .get_leaf_id()
                .await
                .map_err(session_to_harness_err)?
                != leaf
        {
            return Ok(None);
        }
        let mut appended = Vec::new();
        for entry in staged {
            if let Entry::Message(entry) = self.append_provisioned_locked(entry).await? {
                appended.push((entry.base.id, entry.message));
            }
        }
        drop(gate);
        self.emit_appended_messages(appended).await;
        let stopped = signal.is_cancelled() || self.stop_round.swap(false, Ordering::SeqCst);
        Ok((resume && runnable && !stopped).then_some(context))
    }
}
