//! Overflow recovery starts from the committed branch, never by repeating a
//! tool batch. The compaction boundary omits only this attempt's terminal entry.
use super::compaction_events::Trigger;
use super::*;

impl AgentHarness {
    pub(super) async fn recover_overflow(
        &self,
        run_id: &str,
        assistant_id: &str,
        trigger: Trigger,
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
        if trigger.will_retry {
            path.pop();
        }
        let Ok(Some(prep)) = self
            .prepare_summary(run_id, trigger, &path, snap.compaction, signal)
            .await
        else {
            return Ok(false);
        };
        if prep.messages_to_summarize.is_empty() && prep.turn_prefix_messages.is_empty() {
            self.compaction_failed(
                run_id,
                trigger,
                false,
                false,
                "No earlier context can be summarized",
            )
            .await;
            return Ok(false);
        }
        let provider = match Self::resolve_provider(&snap.models, &snap.model) {
            Ok(provider) => provider,
            Err(error) => {
                self.compaction_failed(run_id, trigger, false, false, &error.to_string())
                    .await;
                return Ok(false);
            }
        };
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
        let Ok(summary) = self.compact_prepared(run_id, trigger, &prep, &opts).await else {
            return Ok(false);
        };
        let gate = self.message_writes.lock().await;
        if signal.is_cancelled()
            || self.session.binding_id() != binding
            || self
                .view()
                .get_leaf_id()
                .await
                .map_err(session_to_harness_err)?
                .as_deref()
                != Some(assistant_id)
        {
            drop(gate);
            self.compaction_failed(
                run_id,
                trigger,
                signal.is_cancelled(),
                summary.from_extension,
                "Context changed during overflow recovery",
            )
            .await;
            return Ok(false);
        }
        let commit = self
            .persist_compaction_entry(&gate, run_id, &summary.result, trigger.reason)
            .await;
        drop(gate);
        if let Err(error) = commit {
            self.compaction_failed(
                run_id,
                trigger,
                signal.is_cancelled(),
                summary.from_extension,
                &error.to_string(),
            )
            .await;
            return Err(error);
        }
        Ok(true)
    }
}
