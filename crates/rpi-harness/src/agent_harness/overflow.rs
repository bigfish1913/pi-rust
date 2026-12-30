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
        let Ok(Some(prep)) =
            prepare_with_budget(&path, snap.compaction, snap.model.request_byte_limit())
        else {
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
        let _progress = self.compaction_progress(run_id, false).await;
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
