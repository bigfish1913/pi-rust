//! One-shot recovery for provider context-capacity failures.
use super::*;

impl AgentHarness {
    pub(super) async fn recover_overflow(
        &self,
        run_id: &str,
        assistant_id: &str,
        signal: &CancellationToken,
    ) -> HarnessResult<bool> {
        self.validate_native_durable_current().await?;
        let binding = self.session.binding_id();
        let snap = self.snapshot_config()?;
        let mut path = self.branch_path_oldest_first(Some("compaction")).await?;
        let Some(Entry::Message(last)) = path.last() else {
            return Ok(false);
        };
        if last.base.id != assistant_id
            || !last
                .message
                .as_assistant()
                .is_some_and(|m| rpi_ai::overflow::needs_compaction(m, &snap.model))
        {
            return Ok(false);
        }
        if last
            .message
            .as_assistant()
            .is_some_and(|assistant| assistant.stop_reason != StopReason::Stop)
        {
            path.pop();
        }
        // A trailing tool result cannot start a retained tail. If the budget
        // runs out inside the final batch there is no later cut, so the normal
        // scan retains the entire branch. Only for overflow recovery, let it
        // reach the assistant that issued these calls.
        let trailing_tokens = path
            .iter()
            .rev()
            .filter_map(Entry::as_message)
            .take_while(|message| matches!(message, AgentMessage::ToolResult(_)))
            .map(crate::compaction::estimate_tokens)
            .fold(0i64, i64::saturating_add);
        let mut settings = snap.compaction;
        if trailing_tokens > 0 {
            settings.keep_recent_tokens = settings
                .keep_recent_tokens
                .max(trailing_tokens.saturating_add(1));
        }
        let Ok(Some(prep)) = prepare_compaction(&path, settings) else {
            return Ok(false);
        };
        if prep.messages_to_summarize.is_empty() && prep.turn_prefix_messages.is_empty() {
            return Ok(false);
        }
        let provider = Self::resolve_provider(&snap.models, &snap.model).or_else(|_| {
            snap.models
                .first()
                .cloned()
                .ok_or_else(|| HarnessError::agent("No provider for compaction"))
        })?;
        let opts = CompactionLlmOptions {
            provider,
            model: snap.model,
            api_key: None,
            signal: signal.clone(),
            thinking_level: Some(snap.thinking_level),
            retry: None,
            custom_instructions: None,
            stream_options: snap.stream_options,
        };
        let _progress = crate::events::CompactionProgressGuard::new(&self.bus, &self.lane, false);
        let summary = match self.compact_prepared(run_id, false, &prep, &opts).await {
            Ok(summary) => summary,
            Err(_) => return Ok(false),
        };
        if signal.is_cancelled()
            || self.session.binding_id() != binding
            || self
                .session
                .view(&self.lane)
                .get_leaf_id()
                .await
                .map_err(session_to_harness_err)?
                .as_deref()
                != Some(assistant_id)
        {
            return Ok(false);
        }
        self.persist_compaction_entry(run_id, &summary, CompactionReason::Overflow)
            .await?;
        Ok(true)
    }
}
