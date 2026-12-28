use rpi_ai::{
    providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep},
    types::{StopReason, UserMessage},
};
use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane, HarnessRunOutcome},
    events::{HarnessEvent, WatchHandle},
    execution::{ExecutionEvent, ExecutionObserver, ExecutionReceiver},
    session::types::{Entry, EntryQuery},
    types::{AgentHarnessOptions, CompactionSettings, RetryPolicy},
};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct SummaryHook;
impl rpi_ai::ProviderHooks for SummaryHook {
    fn has_execution_hook(&self, kind: &str) -> bool {
        kind == "custom_compaction"
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        _event: serde_json::Value,
        _signal: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<serde_json::Value>, String>> {
        Box::pin(async move {
            (kind == "custom_compaction")
                .then(|| serde_json::json!("Earlier task summarized successfully."))
                .ok_or_else(|| "unexpected hook".into())
                .map(Some)
        })
    }
}

/// Compaction progress as seen by the execution observer and by a local listener.
struct ProgressLog {
    observed: ExecutionReceiver,
    local: Arc<Mutex<Vec<(bool, bool)>>>,
    _watch: WatchHandle<()>,
}
impl ProgressLog {
    fn new(harness: &AgentHarness) -> Self {
        let (observer, observed) = ExecutionObserver::channel(256, CancellationToken::new());
        harness.set_execution_observer(Some(observer));
        let local = Arc::new(Mutex::new(Vec::new()));
        let events = local.clone();
        let mut watch = harness.events().watch(|| ());
        watch.start(Arc::new(move |event| {
            if let HarnessEvent::CompactionProgress(progress) = event {
                events
                    .lock()
                    .unwrap()
                    .push((progress.manual, progress.active));
            }
        }));
        Self {
            observed,
            local,
            _watch: watch,
        }
    }
    fn assert_one_automatic_compaction(mut self, run: &str) {
        let expected = [(false, true), (false, false)];
        assert_eq!(*self.local.lock().unwrap(), expected, "local listener");
        let mut observed = Vec::new();
        while let Ok(event) = self.observed.try_recv() {
            if let ExecutionEvent::CompactionProgress {
                run_id,
                manual,
                active,
                ..
            } = event
            {
                assert_eq!(run_id, run);
                observed.push((manual, active));
            }
        }
        assert_eq!(observed, expected, "execution observer");
    }
}

#[tokio::test]
async fn context_overflow_compacts_once_retries_from_durable_branch_and_drops_failed_response() {
    let script = FauxScript::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let capture = requests.clone();
    let mut overflow = faux_assistant_message("failed response", StopReason::Error);
    overflow.error_message = Some("context_length_exceeded".into());
    script.set_responses(vec![
        FauxStep::message(overflow),
        FauxStep::factory(move |ctx| {
            capture
                .lock()
                .unwrap()
                .push(serde_json::to_string(&ctx.messages).unwrap());
            faux_assistant_message("recovered", StopReason::Stop)
        }),
    ]);
    let provider = FauxProvider::new(script);
    let mut model = provider.default_model().clone();
    model.context_window = 200_000;
    model.max_tokens = 4000;
    let harness = AgentHarness::create(AgentHarnessOptions {
        model,
        models: vec![provider],
        provider_hooks: Some(Arc::new(SummaryHook)),
        retry: RetryPolicy {
            enabled: false,
            ..Default::default()
        },
        compaction: CompactionSettings {
            enabled: true,
            reserve_tokens: 64,
            keep_recent_tokens: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    for i in 0..3 {
        harness
            .session()
            .append_message(UserMessage::new("earlier task ".repeat(40), i).into())
            .await
            .unwrap();
        harness
            .session()
            .append_message(faux_assistant_message("earlier answer", StopReason::Stop).into())
            .await
            .unwrap();
    }
    let progress = ProgressLog::new(&harness);
    let result = harness
        .prompt_text("preserve this instruction", vec![])
        .await
        .unwrap();
    progress.assert_one_automatic_compaction(&result.run_id);
    assert!(
        matches!(result.outcome, HarnessRunOutcome::Completed { .. }),
        "outcome: {:?}",
        result.outcome
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("preserve this instruction"));
    assert!(!requests[0].contains("failed response"));
    let entries = harness
        .session()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Compaction(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn non_capacity_rate_limit_does_not_trigger_overflow_recovery() {
    let script = FauxScript::new();
    let mut response = faux_assistant_message("rate", StopReason::Error);
    response.error_message = Some("rate limit: too many tokens".into());
    script.set_responses(vec![FauxStep::message(response)]);
    let provider = FauxProvider::new(script);
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        compaction: CompactionSettings {
            enabled: true,
            reserve_tokens: 64,
            keep_recent_tokens: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let result = harness.prompt_text("short", vec![]).await.unwrap();
    assert!(matches!(result.outcome, HarnessRunOutcome::Failed { .. }));
    let entries = harness
        .session()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap();
    assert!(!entries
        .iter()
        .any(|entry| matches!(entry, Entry::Compaction(_))));
}

#[tokio::test]
async fn a_second_capacity_error_stops_after_one_compaction() {
    let script = FauxScript::new();
    let mut first = faux_assistant_message("first overflow", StopReason::Error);
    first.error_message = Some("context_length_exceeded".into());
    let mut second = faux_assistant_message("second overflow", StopReason::Error);
    second.error_message = Some("context_length_exceeded".into());
    script.set_responses(vec![FauxStep::message(first), FauxStep::message(second)]);
    let provider = FauxProvider::new(script);
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        provider_hooks: Some(Arc::new(SummaryHook)),
        retry: RetryPolicy {
            enabled: false,
            ..Default::default()
        },
        compaction: CompactionSettings {
            enabled: true,
            reserve_tokens: 64,
            keep_recent_tokens: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    harness
        .session()
        .append_message(UserMessage::new("old context ".repeat(80), 1).into())
        .await
        .unwrap();
    let result = harness
        .prompt_text("trigger overflow", vec![])
        .await
        .unwrap();
    assert!(matches!(result.outcome, HarnessRunOutcome::Failed { .. }));
    let entries = harness
        .session()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Compaction(_)))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_failed_overflow_summary_still_reports_one_start_and_stop() {
    let script = FauxScript::new();
    let mut overflow = faux_assistant_message("overflow", StopReason::Error);
    overflow.error_message = Some("context_length_exceeded".into());
    let summaries = Arc::new(Mutex::new(0));
    let requested = summaries.clone();
    script.set_responses(vec![
        FauxStep::message(overflow),
        FauxStep::factory(move |_| {
            *requested.lock().unwrap() += 1;
            let mut refused = faux_assistant_message("refused", StopReason::Error);
            refused.error_message = Some("summary refused".into());
            refused
        }),
    ]);
    let provider = FauxProvider::new(script);
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        retry: RetryPolicy {
            enabled: false,
            ..Default::default()
        },
        compaction: CompactionSettings {
            enabled: true,
            reserve_tokens: 64,
            keep_recent_tokens: 2,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    harness
        .session()
        .append_message(UserMessage::new("old context ".repeat(80), 1).into())
        .await
        .unwrap();
    let progress = ProgressLog::new(&harness);
    let result = harness
        .prompt_text("trigger overflow", vec![])
        .await
        .unwrap();
    assert!(matches!(result.outcome, HarnessRunOutcome::Failed { .. }));
    assert_eq!(*summaries.lock().unwrap(), 1);
    let entries = harness
        .session()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap();
    assert!(!entries
        .iter()
        .any(|entry| matches!(entry, Entry::Compaction(_))));
    progress.assert_one_automatic_compaction(&result.run_id);
}
