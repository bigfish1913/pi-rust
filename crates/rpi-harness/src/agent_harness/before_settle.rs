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
    ContextEdit {
        target_id: String,
        replacement: Value,
    },
    Compaction {
        summary: String,
        first_kept_entry_id: Value,
        details: Option<Value>,
    },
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
fn validate_entry(
    value: &Value,
    path: &[Entry],
    options: &SessionContextBuildOptions,
) -> Option<ProvisionedKind> {
    let draft: Draft = serde_json::from_value(value.clone()).ok()?;
    if let Draft::Custom {
        custom_type: name, ..
    }
    | Draft::CustomMessage {
        custom_type: name, ..
    } = &draft
    {
        if name.trim().is_empty()
            || name.len() > 128
            || name.starts_with("rpi.")
            || crate::durable::reserved_control_type(name)
            || crate::session::types::is_tool_program_body_type(name)
        {
            return None;
        }
    }
    match draft {
        Draft::ContextEdit {
            target_id,
            replacement,
        } => crate::session::context_edits::draft(path, &target_id, replacement),
        Draft::Compaction {
            summary,
            first_kept_entry_id,
            details,
        } => {
            crate::compaction::compaction::validate_summary(&summary).ok()?;
            let projected = build_context_entries(path, options);
            let first = if first_kept_entry_id.is_null() {
                projected.len()
            } else {
                let id = first_kept_entry_id.as_str()?;
                projected.iter().position(|entry| entry.id() == id)?
            };
            if projected
                .get(first)
                .is_some_and(|entry| matches!(entry, Entry::Compaction(_)))
            {
                return None;
            }
            let mut messages = Vec::new();
            let mut cut = 0;
            for (index, entry) in projected.iter().enumerate() {
                messages.extend(session_entry_to_context_messages(
                    entry, index, &projected, options,
                ));
                if index < first {
                    cut = messages.len();
                }
            }
            if matches!(messages.get(cut), Some(AgentMessage::ToolResult(_))) {
                return None;
            }
            let tokens_before =
                crate::compaction::tokens::estimate_stored_context(&messages).tokens;
            Some(ProvisionedKind::Compaction {
                summary,
                retained_tail: messages.split_off(cut),
                tokens_before,
                details,
                usage: None,
            })
        }
        Draft::Custom { custom_type, data } => Some(ProvisionedKind::Custom { custom_type, data }),
        Draft::CustomMessage {
            custom_type,
            content,
            display,
            details,
        } => {
            let valid = match &content {
                UserContent::Text(s) => !s.trim().is_empty(),
                UserContent::Blocks(blocks) => {
                    !blocks.is_empty()
                        && blocks.len() <= 32
                        && blocks.iter().all(|b| match b {
                            Content::Text(t) => {
                                !t.text.trim().is_empty() && t.text_signature.is_none()
                            }
                            Content::Image(image) => {
                                rpi_tools::image_processing::validate_rpc_inline_image(
                                    &image.data,
                                    &image.mime_type,
                                )
                                .is_ok()
                            }
                            _ => false,
                        })
                }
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
        continuations_used: u32,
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
                "continuationsUsed":continuations_used,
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
            let may_resume = continuations_used
                < value["maxContinuations"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(1);
            if resume && !may_resume && patch.entries.is_some() && patch.resume != Some(false) {
                continue;
            }
            if let Some(drafts) = patch.entries {
                if drafts.len() > 32 {
                    continue;
                }
                let previous = path.split_off(original_len);
                let mut next = Vec::new();
                for draft in &drafts {
                    let Some(kind) = validate_entry(draft, &path, options) else {
                        break;
                    };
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
                    next.push(provisioned);
                }
                if next.len() != drafts.len() {
                    path.truncate(original_len);
                    path.extend(previous);
                    continue;
                }
                entries = drafts;
                staged = next;
            }
            // The bridge supplies the limit beside the untrusted patch. A handler
            // cannot borrow an earlier callback's grant to replace a pending draft.
            if let Some(next) = patch.resume {
                if !next || may_resume {
                    resume = next;
                }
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
            let committed = if matches!(&entry.kind,ProvisionedKind::Custom{custom_type,..} if custom_type==crate::session::context_edits::TYPE)
            {
                self.session
                    .append_context_edit(entry, &self.lane)
                    .await
                    .map_err(session_to_harness_err)?
            } else {
                self.append_provisioned_locked(entry).await?
            };
            if let Entry::Message(entry) = committed {
                appended.push((entry.base.id, entry.message));
            }
        }
        drop(gate);
        self.emit_appended_messages(appended).await;
        let stopped = signal.is_cancelled() || self.stop_round.swap(false, Ordering::SeqCst);
        Ok((resume && runnable && !stopped).then_some(context))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundary_checks_images_and_never_adopts_forged_usage() {
        let check = |draft| validate_entry(&draft, &[], &Default::default());
        let mut image = json!({"type":"custom_message","customType":"attachment","display":true,"content":[{"type":"image","mimeType":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNg4RD4DwABTAEc6BPG4AAAAABJRU5ErkJggg=="}]});
        assert!(check(image.clone()).is_some());
        image["content"][0]["data"] = json!("invalid");
        assert!(check(image).is_none());
        assert!(check(json!({"type":"compaction","firstKeptEntryId":null,"summary":"A valid summary.","usage":{"input":4}})).is_none());
        assert!(check(
            json!({"type":"compaction","firstKeptEntryId":"foreign","summary":"A valid summary."})
        )
        .is_none());
    }
}
