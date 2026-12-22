use rpi_ai::{
    providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep},
    types::{StopReason, UserMessage},
};
use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane, CompactionOutcome, HarnessRunOutcome},
    types::{AgentHarnessOptions, CompactionSettings, RetryPolicy},
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct Observer {
    events: Mutex<Vec<Value>>,
    custom: bool,
}
impl rpi_ai::ProviderHooks for Observer {
    fn has_execution_hook(&self, kind: &str) -> bool {
        kind == "session_compact_failed" || (kind == "custom_compaction" && self.custom)
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        event: Value,
        signal: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            assert!(!signal.is_cancelled());
            if kind == "custom_compaction" {
                return Ok(Some(json!("# Heading")));
            }
            self.events.lock().unwrap().push(event);
            Err("observer must not change the outcome".into())
        })
    }
}

#[tokio::test]
async fn manual_threshold_abort_and_custom_summary_failures_notify_exactly_once() {
    for (automatic, custom, stop) in [
        (false, false, StopReason::Error),
        (true, false, StopReason::Error),
        (false, true, StopReason::Stop),
        (true, true, StopReason::Stop),
        (false, false, StopReason::Aborted),
        (true, false, StopReason::Aborted),
        (false, false, StopReason::Stop),
    ] {
        let script = FauxScript::new();
        let mut reply = faux_assistant_message("A valid summary of the original task", stop);
        if stop != StopReason::Stop {
            reply.error_message = Some("summary failed".into());
        }
        // A successful split turn also asks for a turn-prefix summary.
        script.set_responses(vec![
            FauxStep::message(reply),
            FauxStep::text("A valid summary of the retained turn prefix"),
        ]);
        let provider = FauxProvider::new(script);
        let mut model = provider.default_model().clone();
        model.context_window = 120;
        let observer = Arc::new(Observer {
            events: Mutex::default(),
            custom,
        });
        let harness = AgentHarness::create(AgentHarnessOptions {
            model,
            models: vec![provider],
            provider_hooks: Some(observer.clone()),
            retry: RetryPolicy {
                enabled: false,
                ..Default::default()
            },
            compaction: CompactionSettings {
                enabled: automatic,
                reserve_tokens: 20,
                keep_recent_tokens: 1,
            },
            ..Default::default()
        })
        .await
        .unwrap();
        for i in 0..6 {
            harness
                .session()
                .append_message(UserMessage::new("synthetic task ".repeat(100), i).into())
                .await
                .unwrap();
            harness
                .session()
                .append_message(faux_assistant_message("reply", StopReason::Stop).into())
                .await
                .unwrap();
        }
        let success = stop == StopReason::Stop && !custom;
        let run_id = if automatic {
            let result = harness
                .prompt_text(&"continue ".repeat(100), vec![])
                .await
                .unwrap();
            assert!(
                matches!(result.outcome, HarnessRunOutcome::Failed { .. }),
                "{:?}",
                result.outcome
            );
            result.run_id
        } else {
            let result = harness.compact(None).await.unwrap();
            assert_eq!(
                matches!(result.outcome, CompactionOutcome::Completed { .. }),
                success,
                "{:?}",
                result.outcome
            );
            result.run_id
        };
        let events = observer.events.lock().unwrap();
        if success {
            assert!(events.is_empty());
            continue;
        }
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert_eq!(event["runId"], run_id);
        assert_eq!(
            event["reason"],
            if automatic { "threshold" } else { "manual" }
        );
        assert_eq!(event["fromExtension"], custom);
        assert_eq!(event["willRetry"], false);
        assert_eq!(event["aborted"], stop == StopReason::Aborted, "{event}");
        assert_eq!(
            event.get("errorMessage").is_none(),
            stop == StopReason::Aborted
        );
    }
}
