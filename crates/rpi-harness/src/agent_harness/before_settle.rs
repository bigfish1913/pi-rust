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
        || name.trim() != name
        || name.starts_with("rpi.")
        || matches!(name.as_str(), "runResume" | "runBudget")
        || crate::tool_program_journal::is_reserved_custom_type(name)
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
            // Reject unknown block fields that a permissive content decoder
            // would otherwise discard (including extra identity fields).
            if serde_json::to_value(&content).ok()? != value["content"] {
                return None;
            }
            let valid = match &content {
                UserContent::Text(s) => !s.trim().is_empty(),
                UserContent::Blocks(blocks) => {
                    (1..=32).contains(&blocks.len()) && blocks.iter().all(|block| {
                        matches!(block, Content::Text(t) if !t.text.trim().is_empty() && t.text_signature.is_none())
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
        hooks: &Arc<dyn rpi_ai::ProviderHooks>,
    ) -> HarnessResult<Option<Vec<AgentMessage>>> {
        let binding = self.session.binding_id();
        let current = || {
            let installed = self.inner.lock().unwrap().provider_hooks.clone();
            !signal.is_cancelled()
                && self.session.binding_id() == binding
                && installed.as_ref().is_some_and(|h| Arc::ptr_eq(h, hooks))
                && hooks.has_execution_hook("agent_before_settle")
        };
        // A custom storage backend without branch generations cannot safely
        // authorize writes after a foreign callback. Leave the run unchanged.
        let Ok(mut branch) = self.session.tool_program_branch(&self.lane).await else {
            return Ok(None);
        };
        let mut path = self.branch_path_oldest_first(Some("compaction")).await?;
        if path.last().map(Entry::id) != branch.leaf_id.as_deref() {
            return Ok(None);
        }
        let original_len = path.len();
        let mut entries = Vec::<Value>::new();
        let mut staged = Vec::<ProvisionedEntry>::new();
        let mut resume = false;
        let mut more = true;
        for index in 0..32 {
            if !more {
                break;
            }
            if !current()
                || self
                    .session
                    .tool_program_branch(&self.lane)
                    .await
                    .map_err(session_to_harness_err)?
                    != branch
            {
                return Ok(None);
            }
            let projected = build_context_entries(&path, options);
            let mut sources = Vec::new();
            let mut context = Vec::new();
            for (i, entry) in projected.iter().enumerate() {
                let messages = session_entry_to_context_messages(entry, i, &projected, options);
                if !messages.is_empty() {
                    sources.push(json!({
                        "sourceEntry": {"id": entry.id(), "type": entry.base().entry_type},
                        "messages": messages,
                    }));
                }
                context.extend(messages);
            }
            let llm = harness_convert_to_llm(context.clone());
            let runnable = allow_continue
                && !staged.is_empty()
                && matches!(llm.last(), Some(rpi_ai::types::Message::User(_)));
            let event = json!({
                "kind": "agent_before_settle", "sessionId": branch.session_id, "lane": self.lane,
                "runId": run_id, "handlerIndex": index, "outcome": outcome,
                "entries": entries, "continue": resume,
                "context": {
                    "contextEntries": sources, "contextMessages": context, "llmMessages": llm,
                    "pendingMessages": self.boundary_pending(), "canContinue": runnable
                }
            });
            let decision = hooks
                .execution_hook("agent_before_settle", event, signal.clone())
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
        if staged.is_empty() {
            return Ok(None);
        }
        // Serialize the branch check with every facade mutation. No plugin
        // callback, event delivery or queue drain runs inside the write gates.
        let gate = self.message_writes.lock().await;
        let committed = self
            .session
            .with_mutation(|session| async move {
                if session
                    .tool_program_branch(&self.lane)
                    .await
                    .map_err(session_to_harness_err)?
                    != branch
                    || !current()
                {
                    return Ok::<_, HarnessError>(None);
                }
                let mut appended = Vec::new();
                for entry in staged {
                    let entry = session
                        .append_entry(entry, &self.lane)
                        .await
                        .map_err(session_to_harness_err)?;
                    branch.leaf_id = Some(entry.id().to_owned());
                    if let Entry::Message(entry) = entry {
                        appended.push((entry.base.id, entry.message));
                    }
                }
                Ok(Some((appended, branch)))
            })
            .await?;
        drop(gate);
        let Some((appended, branch)) = committed else {
            return Ok(None);
        };
        self.emit_appended_messages(appended).await;
        if !resume || !allow_continue || !current() || self.stop_round.swap(false, Ordering::SeqCst)
        {
            return Ok(None);
        }
        // Synthetic preview sequence numbers and timestamps never reach the
        // provider. Project the committed entries with their real identities.
        let path = self.branch_path_oldest_first(Some("compaction")).await?;
        let context = build_session_context_owned(path, options).messages;
        if self
            .session
            .tool_program_branch(&self.lane)
            .await
            .map_err(session_to_harness_err)?
            != branch
            || !current()
            || self.stop_round.swap(false, Ordering::SeqCst)
            || !matches!(
                harness_convert_to_llm(context.clone()).last(),
                Some(rpi_ai::types::Message::User(_))
            )
        {
            return Ok(None);
        }
        Ok(Some(context))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_user_defined_data_and_unsigned_text_can_be_staged() {
        let state = json!({"type":"custom","customType":"note","data":{"n":1}});
        let text = json!({"type":"custom_message","customType":"note","display":true,
            "content":[{"type":"text","text":"next"}]});
        assert!(validate(&[state.clone(), text.clone()]).is_some());
        assert!(validate(&vec![state.clone(); 33]).is_none());
        for name in [
            "",
            "rpi.internal",
            "rpi.durable.actor",
            "runBudget",
            "runResume",
            " rpi.internal",
        ] {
            let mut bad = text.clone();
            bad["customType"] = json!(name);
            assert!(validate(&[state.clone(), bad]).is_none(), "{name}");
        }
        for content in [
            json!(" "),
            json!([]),
            json!([{"type":"text","text":"x","textSignature":"fake"}]),
            json!([{"type":"image","mimeType":"image/png","data":"AA=="}]),
            json!([{"type":"toolCall","id":"call","name":"echo","arguments":{}}]),
            json!([{"type":"text","text":"x","role":"assistant"}]),
        ] {
            let mut bad = text.clone();
            bad["content"] = content;
            assert!(validate(&[state.clone(), bad]).is_none());
        }
        for bad in [
            json!({"type":"context_edit","targetId":"a","replacement":null}),
            json!({"type":"compaction","summary":"old","firstKeptEntryId":null}),
            json!({"type":"custom","customType":"note","id":"forged"}),
        ] {
            assert!(validate(&[state.clone(), bad]).is_none());
        }
    }
}
