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
    advanced: bool,
    id: &str,
) -> Option<ProvisionedKind> {
    let draft: Draft = serde_json::from_value(value.clone()).ok()?;
    let name = match &draft {
        Draft::Custom { custom_type, .. } | Draft::CustomMessage { custom_type, .. } => custom_type,
        _ if !advanced => return None,
        Draft::ContextEdit {
            target_id,
            replacement,
        } => {
            return crate::session::context_edits::draft(path, target_id, replacement.clone(), id);
        }
        Draft::Compaction {
            summary,
            first_kept_entry_id,
            details,
        } => {
            crate::compaction::compaction::validate_summary(summary).ok()?;
            // Derive the tail from the staged projection. Plugins supply only
            // the cut, never retained messages, token counts or accounting.
            let projected = build_context_entries(path, options);
            let first = if first_kept_entry_id.is_null() {
                projected.len()
            } else {
                let target = first_kept_entry_id.as_str()?;
                let index = projected.iter().position(|entry| entry.id() == target)?;
                if !crate::compaction::cut_point::is_valid_cut_point(&projected[index]) {
                    return None;
                }
                index
            };
            let mut messages = Vec::new();
            let mut cut = 0;
            for (index, entry) in projected.iter().enumerate() {
                let visible = session_entry_to_context_messages(entry, index, &projected, options);
                if index == first && visible.is_empty() {
                    return None;
                }
                messages.extend(visible);
                if index < first {
                    cut = messages.len();
                }
            }
            let tokens_before =
                crate::compaction::tokens::estimate_stored_context(&messages).tokens;
            return Some(ProvisionedKind::Compaction {
                summary: summary.clone(),
                retained_tail: messages.split_off(cut),
                tokens_before,
                details: details.clone(),
                usage: None,
            });
        }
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
        Draft::ContextEdit { .. } | Draft::Compaction { .. } => unreachable!(),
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
                    (1..=32).contains(&blocks.len())
                        && blocks.iter().all(|block| match block {
                            Content::Text(t) => {
                                !t.text.trim().is_empty() && t.text_signature.is_none()
                            }
                            Content::Image(image) if advanced => {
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
        let mut protected = false;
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
                "continuationsUsed": continuations_used,
                // The native bridge substitutes each registration's limit. Other
                // providers retain the original one-continuation preview.
                "continuationEligible": runnable,
                "context": {
                    "contextEntries": sources, "contextMessages": context, "llmMessages": llm,
                    "pendingMessages": self.boundary_pending(), "canContinue": runnable && continuations_used == 0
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
            // A basic handler can preview a protected list, but cannot replace
            // it or trigger a continuation on the advanced handler's behalf.
            let advanced = value["contextDrafts"] == true;
            if protected && !advanced {
                continue;
            }
            // The host envelope, never the plugin patch, sets the per-handler
            // ceiling. All registrations compare against the same run count.
            let limit = value["maxContinuations"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1);
            let may_resume = continuations_used < limit;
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
                    let id = self.next_entry_id();
                    let Some(kind) = validate_entry(draft, &path, options, advanced, &id) else {
                        break;
                    };
                    let provisioned = ProvisionedEntry { id, kind };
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
                protected = next.iter().any(|entry| match &entry.kind {
                    ProvisionedKind::Compaction { .. } => true,
                    ProvisionedKind::Custom { custom_type, .. } => {
                        custom_type == crate::session::context_edits::TYPE
                    }
                    ProvisionedKind::Message {
                        message: AgentMessage::Custom(c),
                        ..
                    } => c.content.iter().any(|b| matches!(b, Content::Image(_))),
                    _ => false,
                });
                entries = drafts;
                staged = next;
            }
            if let Some(next) = patch.resume {
                if !next || may_resume {
                    resume = next;
                }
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
                    let edit = matches!(&entry.kind, ProvisionedKind::Custom { custom_type, .. }
                        if custom_type == crate::session::context_edits::TYPE);
                    let entry = if edit {
                        session.append_context_edit(entry, &self.lane).await
                    } else {
                        session.append_entry(entry, &self.lane).await
                    }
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

    fn validate(drafts: &[Value]) -> Option<Vec<ProvisionedKind>> {
        if drafts.len() > 32 {
            return None;
        }
        drafts
            .iter()
            .map(|d| validate_entry(d, &[], &Default::default(), false, "test"))
            .collect()
    }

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
    #[test]
    fn boundary_checks_images_and_never_adopts_forged_usage() {
        let check = |draft| validate_entry(&draft, &[], &Default::default(), true, "test");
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
