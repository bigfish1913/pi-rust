use rpi_ai::providers::faux::{FauxProvider, FauxScript, FauxStep};
use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane, HarnessRunOutcome},
    session::types::{Entry, EntryQuery},
    types::{AgentHarnessOptions, RetryPolicy},
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Probe {
    events: Mutex<Vec<Value>>,
    pause: bool,
    invalid: bool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl rpi_ai::ProviderHooks for Probe {
    fn has_execution_hook(&self, kind: &str) -> bool {
        kind == "agent_before_settle"
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        event: Value,
        _: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            assert_eq!(kind, "agent_before_settle");
            let index = event["handlerIndex"].as_u64().unwrap();
            self.events.lock().unwrap().push(event);
            if self.pause && index == 0 {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let patch = if index == 0 {
                json!({"entries":[{"type":"custom","customType":"fixture.state","data":1},{"type":"custom_message","customType":if self.invalid{"rpi.durable.actor"}else{"fixture.note"},"content":"more input","display":true}]})
            } else {
                json!({"continue":true})
            };
            Ok(Some(json!({"patch":patch,"more":index==0})))
        })
    }
}
async fn harness(probe: Arc<Probe>) -> AgentHarness {
    let script = FauxScript::new();
    script.set_responses(vec![FauxStep::text("first"), FauxStep::text("second")]);
    let provider = FauxProvider::new(script);
    AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        provider_hooks: Some(probe),
        retry: RetryPolicy {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn reprojects_valid_drafts_in_order_and_bounds_continuation() {
    for invalid in [false, true] {
        let probe = Arc::new(Probe {
            invalid,
            ..Default::default()
        });
        let h = harness(probe.clone()).await;
        let result = h.prompt_text("input", vec![]).await.unwrap();
        let HarnessRunOutcome::Completed {
            final_message,
            final_entry_id,
            leaf_id,
        } = result.outcome
        else {
            panic!("unexpected result: {:?}", result.outcome)
        };
        let entries = h
            .session()
            .find_entries(&EntryQuery::default())
            .await
            .unwrap();
        let history = serde_json::to_string(&entries).unwrap();
        assert_eq!(
            history.matches("fixture.state").count(),
            if invalid { 0 } else { 2 }
        );
        assert_eq!(
            history.matches("more input").count(),
            if invalid { 0 } else { 2 }
        );
        assert!(!history.contains("rpi.durable.actor"));
        let final_entry = h.get_entry(&final_entry_id).await.unwrap().unwrap();
        assert!(matches!(final_entry, Entry::Message(_)));
        assert_eq!(leaf_id == final_entry_id, invalid);
        assert!(serde_json::to_string(&final_message)
            .unwrap()
            .contains(if invalid { "first" } else { "second" }));
        let events = probe.events.lock().unwrap();
        assert_eq!(events.len(), if invalid { 2 } else { 4 });
        assert_eq!(events[0]["context"]["canContinue"], false);
        assert_eq!(events[1]["context"]["canContinue"], !invalid);
        assert_eq!(
            events[1]["entries"].as_array().unwrap().len(),
            if invalid { 0 } else { 2 }
        );
        if !invalid {
            assert_eq!(
                events[1]["context"]["llmMessages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["role"],
                "user"
            );
        }
    }
}
#[tokio::test]
async fn stopping_or_cancelling_during_the_handler_never_opens_a_new_request() {
    for abort in [true, false] {
        let probe = Arc::new(Probe {
            pause: true,
            ..Default::default()
        });
        let h = harness(probe.clone()).await;
        let active = h.clone();
        let task = tokio::spawn(async move { active.prompt_text("input", vec![]).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), probe.entered.notified())
            .await
            .unwrap();
        if abort {
            let run_id = probe.events.lock().unwrap()[0]["runId"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(h.request_abort(&run_id).await.unwrap());
        } else {
            h.request_stop_round();
        }
        probe.release.notify_one();
        task.await.unwrap().unwrap();
        let history = serde_json::to_string(
            &h.session()
                .find_entries(&EntryQuery::default())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!history.contains("second"));
        if abort {
            assert!(!history.contains("more input"));
        }
    }
}
