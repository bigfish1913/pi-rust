//! Report a failure at the stage that owns it. An observer can neither
//! replace a summary nor change the retry or cancellation decision.
use super::*;
use crate::compaction::compaction::CompactionErrorCode;
use crate::compaction::{CompactResult, CompactionError, CompactionPreparation};

pub(super) struct Summary {
    pub result: CompactResult,
    pub from_extension: bool,
}
pub(super) struct SummaryFailure {
    pub error: CompactionError,
    // A policy or extension rejection stops the turn. Ordinary automatic
    // summarization failures keep their existing best-effort behavior.
    pub rejected: bool,
}
impl AgentHarness {
    pub(super) async fn compaction_failed(
        &self,
        run_id: &str,
        reason: CompactionReason,
        aborted: bool,
        from_extension: bool,
        error: &str,
    ) {
        let mut event = serde_json::json!({"kind":"session_compact_failed","reason":reason,"runId":run_id,"aborted":aborted,"willRetry":reason==CompactionReason::Overflow,"fromExtension":from_extension});
        if !aborted {
            event["errorMessage"] = error.chars().take(4096).collect::<String>().into();
        }
        // Delivery must also work after the operation token has been cancelled.
        let _ = self
            .check_operation("session_compact_failed", event, CancellationToken::new())
            .await;
    }
    pub(super) async fn prepare_summary(
        &self,
        run_id: &str,
        reason: CompactionReason,
        path: &[Entry],
        settings: CompactionSettings,
        signal: &CancellationToken,
    ) -> Result<Option<CompactionPreparation>, CompactionError> {
        let prep = prepare_compaction(path, settings);
        if let Err(error) = &prep {
            self.compaction_failed(
                run_id,
                reason,
                signal.is_cancelled() || error.code == CompactionErrorCode::Aborted,
                false,
                &error.message,
            )
            .await;
        }
        prep
    }
    pub(super) async fn compact_prepared(
        &self,
        run_id: &str,
        reason: CompactionReason,
        prep: &CompactionPreparation,
        opts: &CompactionLlmOptions,
    ) -> Result<Summary, SummaryFailure> {
        if reason != CompactionReason::Manual {
            let event =
                serde_json::json!({"runId":run_id,"reason":reason,"customInstructions":null});
            if let Err(error) = self
                .check_operation("before_compact", event, opts.signal.clone())
                .await
            {
                self.compaction_failed(
                    run_id,
                    reason,
                    opts.signal.is_cancelled(),
                    false,
                    &error.to_string(),
                )
                .await;
                return Err(SummaryFailure {
                    error: CompactionError::summarization_failed(error.to_string()),
                    rejected: true,
                });
            }
        }
        let (result, from_extension) =
            match self.extension_summary(run_id, reason, prep, opts).await {
                Ok(Some(summary)) => (Ok(summary), true),
                Ok(None) => (compact(prep, opts).await, false),
                Err(error) => (Err(error), true),
            };
        match result {
            Ok(result) => Ok(Summary {
                result,
                from_extension,
            }),
            Err(error) => {
                self.compaction_failed(
                    run_id,
                    reason,
                    opts.signal.is_cancelled() || error.code == CompactionErrorCode::Aborted,
                    from_extension,
                    &error.message,
                )
                .await;
                Err(SummaryFailure {
                    error,
                    rejected: from_extension,
                })
            }
        }
    }
    pub(super) async fn commit_summary(
        &self,
        run_id: &str,
        summary: &Summary,
        reason: CompactionReason,
    ) -> HarnessResult<Entry> {
        let result = self
            .persist_compaction_entry(run_id, &summary.result, reason)
            .await;
        if let Err(error) = &result {
            self.compaction_failed(
                run_id,
                reason,
                false,
                summary.from_extension,
                &error.to_string(),
            )
            .await;
        }
        result
    }
}
