use rpi_ai::{
    providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep},
    types::{StopReason, UserMessage},
};
use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane, HarnessRunOutcome},
    session::types::{Entry, EntryQuery},
    types::{AgentHarnessOptions, CompactionSettings, RetryPolicy},
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Value>>,
    reject: bool,
}
impl rpi_ai::ProviderHooks for Recorder {
    fn has_execution_hook(&self, kind: &str) -> bool {
        matches!(
            kind,
            "before_compact" | "custom_compaction" | "session_compact_failed"
        )
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        event: Value,
        _: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            self.events.lock().unwrap().push(json!([kind, event]));
            Ok((kind == "custom_compaction").then(|| {
                if self.reject {
                    json!("# Heading")
                } else {
                    json!("Earlier task summarized successfully.")
                }
            }))
        })
    }
}

#[tokio::test]
async fn overflow_is_retried_once_with_a_durable_summary_and_no_failed_response_in_context() {
    for case in [
        "capacity", "length", "repeat", "invalid", "disabled", "rate", "silent",
    ] {
        let script = FauxScript::new();
        let mut reply = faux_assistant_message("interrupted attempt", StopReason::Error);
        reply.error_message = Some("context_length_exceeded".into());
        match case {
            "length" => {
                reply.error_message = None;
                reply.stop_reason = StopReason::Length;
            }
            "rate" => reply.error_message = Some("Rate limit: too many tokens".into()),
            "silent" => {
                reply.error_message = None;
                reply.stop_reason = StopReason::Stop;
            }
            _ => {}
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let capture = requests.clone();
        let second = reply.clone();
        script.set_responses(vec![
            FauxStep::message(reply),
            FauxStep::factory(move |ctx| {
                capture
                    .lock()
                    .unwrap()
                    .push(serde_json::to_string(&ctx.messages).unwrap());
                if case == "repeat" {
                    second.clone()
                } else {
                    faux_assistant_message("recovered", StopReason::Stop)
                }
            }),
        ]);
        let provider = FauxProvider::new(script);
        let mut model = provider.default_model().clone();
        model.context_window = if case == "silent" { 2000 } else { 200_000 };
        model.max_tokens = 4000;
        let observer = Arc::new(Recorder {
            reject: case == "invalid",
            ..Default::default()
        });
        let h = AgentHarness::create(AgentHarnessOptions {
            model,
            // Faux estimates usage from the full wire request, including the system prompt.
            system_prompt: (case == "silent").then(|| "extra instruction ".repeat(700)),
            models: vec![provider],
            provider_hooks: Some(observer.clone()),
            retry: RetryPolicy {
                enabled: false,
                ..Default::default()
            },
            compaction: CompactionSettings {
                enabled: case != "disabled",
                reserve_tokens: 64,
                keep_recent_tokens: 2,
            },
            ..Default::default()
        })
        .await
        .unwrap();
        for i in 0..3 {
            h.session()
                .append_message(UserMessage::new("earlier task ".repeat(40), i).into())
                .await
                .unwrap();
            h.session()
                .append_message(faux_assistant_message("earlier answer", StopReason::Stop).into())
                .await
                .unwrap();
        }
        let result = h
            .prompt_text("preserve this instruction", vec![])
            .await
            .unwrap();
        let entries = h
            .session()
            .find_entries(&EntryQuery::default())
            .await
            .unwrap();
        let compacted = entries
            .iter()
            .filter(|e| matches!(e, Entry::Compaction(_)))
            .count();
        let observed = observer.events.lock().unwrap();
        let attempts = requests.lock().unwrap();
        let retry = matches!(case, "capacity" | "length" | "repeat");
        assert_eq!(
            attempts.len(),
            usize::from(retry),
            "{case} {observed:?} {:?}",
            result.outcome
        );
        if retry {
            assert!(
                attempts[0].contains("Earlier task summarized successfully"),
                "{}",
                attempts[0]
            );
            assert!(attempts[0].contains("preserve this instruction"));
            assert!(!attempts[0].contains("interrupted attempt"));
        }
        assert_eq!(
            compacted,
            usize::from(retry || case == "silent"),
            "{case} {observed:?}"
        );
        if matches!(case, "rate" | "disabled") {
            assert!(observed.is_empty());
            continue;
        }
        assert_eq!(observed[0][1]["reason"], "overflow");
        assert_eq!(observed[0][1]["willRetry"], case != "silent");
        assert_eq!(observed[1][1]["reason"], "overflow");
        if matches!(case, "repeat" | "invalid") {
            assert_eq!(observed.len(), 3);
            assert_eq!(observed[2][0], "session_compact_failed");
            assert_eq!(observed[2][1]["willRetry"], case == "invalid");
            assert_eq!(observed[2][1]["fromExtension"], case == "invalid");
            assert!(matches!(result.outcome, HarnessRunOutcome::Failed { .. }));
        } else {
            assert!(
                matches!(result.outcome, HarnessRunOutcome::Completed { .. }),
                "{case}"
            );
        }
    }
}
