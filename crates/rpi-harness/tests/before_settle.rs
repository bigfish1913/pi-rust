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
    advanced: bool,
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
            if self.pause && self.events.lock().unwrap().len() == 1 {
                self.entered.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(15), self.release.notified())
                    .await
                    .unwrap();
            }
            if self.advanced {
                let events = self.events.lock().unwrap();
                let target = &events[0]["context"]["contextEntries"][0]["sourceEntry"]["id"];
                let patch = match index {
                    0 => {
                        json!({"entries":[{"type":"context_edit","targetId":target,"replacement":{"content":"projected"}}]})
                    }
                    1 => {
                        json!({"entries":[{"type":"custom_message","customType":"untrusted","display":true,"content":"overwritten"}],"continue":true})
                    }
                    _ => {
                        json!({"entries":[events[2]["entries"][0],{"type":"compaction","summary":"A summary.","firstKeptEntryId":target}]})
                    }
                };
                return Ok(Some(
                    json!({"patch":patch,"more": index < 2,"contextDrafts":index != 1}),
                ));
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

#[tokio::test]
async fn in_flight_drafts_are_discarded_after_a_write_rewind_or_hook_replacement() {
    for change in ["append", "rewind", "reload"] {
        let probe = Arc::new(Probe {
            pause: true,
            ..Default::default()
        });
        let h = harness(probe.clone()).await;
        let active = h.clone();
        let task = tokio::spawn(async move { active.prompt_text("input", vec![]).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), probe.entered.notified())
            .await
            .unwrap();
        match change {
            "append" => {
                h.session()
                    .append_custom_entry("other", None)
                    .await
                    .unwrap();
            }
            "rewind" => {
                let leaf = h.session().get_leaf_id().await.unwrap().unwrap();
                h.session().move_lane("main", None).await.unwrap();
                h.session().move_lane("main", Some(&leaf)).await.unwrap();
            }
            _ => h
                .set_provider_hooks(Some(Arc::new(Probe::default())))
                .await
                .unwrap(),
        }
        probe.release.notify_one();
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            result.outcome,
            HarnessRunOutcome::Completed { .. }
        ));
        let history = serde_json::to_string(
            &h.session()
                .find_entries(&EntryQuery::default())
                .await
                .unwrap(),
        )
        .unwrap();
        for text in ["fixture.state", "more input", "second"] {
            assert!(!history.contains(text), "{change}: {text}");
        }
    }
}

#[tokio::test]
async fn normal_retry_finishes_before_the_one_settlement_continuation() {
    let probe = Arc::new(Probe::default());
    let script = FauxScript::new();
    let mut error =
        rpi_ai::providers::faux::faux_assistant_message("retry", rpi_ai::StopReason::Error);
    error.error_message = Some("http error 503: service unavailable".into());
    script.set_responses(vec![
        FauxStep::message(error),
        FauxStep::text("first"),
        FauxStep::text("second"),
    ]);
    let provider = FauxProvider::new(script);
    let h = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        provider_hooks: Some(probe.clone()),
        retry: RetryPolicy {
            enabled: true,
            max_retries: 1,
            base_delay_ms: 0,
            max_agent_delay_ms: 0,
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let result = h.prompt_text("input", vec![]).await.unwrap();
    assert!(
        matches!(result.outcome, HarnessRunOutcome::Completed { .. }),
        "{:?}",
        result.outcome
    );
    let events = probe.events.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert!(events.iter().all(|event| event["outcome"] == "completed"));
    assert_eq!(events[3]["context"]["canContinue"], false);
}

#[tokio::test]
async fn sealed_resources_never_expose_the_context_to_settlement_handlers() {
    let probe = Arc::new(Probe::default());
    let h = harness(probe.clone()).await;
    h.seal_resources(vec![]).unwrap();
    let result = h.prompt_text("input", vec![]).await.unwrap();
    assert!(matches!(
        result.outcome,
        HarnessRunOutcome::Completed { .. }
    ));
    assert!(probe.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn basic_handler_cannot_override_an_edit_before_a_later_compaction() {
    let probe = Arc::new(Probe {
        advanced: true,
        ..Default::default()
    });
    let h = harness(probe.clone()).await;
    h.prompt_text("original", vec![]).await.unwrap();
    let entries = h
        .session()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap();
    let compact = entries
        .iter()
        .find_map(|entry| match entry {
            Entry::Compaction(c) => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(compact.retained_tail.len(), 2);
    assert!(compact.usage.is_none());
    assert!(serde_json::to_string(&compact.retained_tail)
        .unwrap()
        .contains("projected"));
    let events = probe.events.lock().unwrap();
    assert_eq!(events.len(), 3);
    for event in &events[1..] {
        assert_eq!(event["continue"], false);
        assert_eq!(event["entries"][0]["type"], "context_edit");
        let preview = event["context"]["llmMessages"].to_string();
        assert!(preview.contains("projected"));
        assert!(!preview.contains("original"));
    }
}

/// The first handler has two continuations. The second only has the default one.
struct LimitsProbe {
    cancel: bool,
    observed: Mutex<Vec<(u64, u64)>>,
}
impl rpi_ai::ProviderHooks for LimitsProbe {
    fn has_execution_hook(&self, kind: &str) -> bool {
        kind == "agent_before_settle"
    }
    fn execution_hook<'a>(
        &'a self,
        _: &'static str,
        event: Value,
        _: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            let used = event["continuationsUsed"].as_u64().unwrap();
            let index = event["handlerIndex"].as_u64().unwrap();
            self.observed.lock().unwrap().push((used, index));
            let draft = |text: &str| json!({"type":"custom_message","customType":"fixture.next","content":text,"display":true});
            let patch = match (index, used) {
                (0, 0 | 1) => json!({"entries":[draft("authorized")],"continue":true}),
                (0, _) => {
                    json!({"entries":[draft("forged")],"continue":true,"maxContinuations":99})
                }
                (1, 0) => json!({}),
                (1, 1) if self.cancel => json!({"continue":false}),
                (1, 1) => json!({"entries":[draft("borrowed")]}),
                _ => json!({"continue":true}),
            };
            Ok(Some(
                json!({"patch":patch,"more":index==0,"maxContinuations":if index==0 {2} else {1}}),
            ))
        })
    }
}

#[tokio::test]
async fn limits_do_not_stack_or_allow_replacing_another_handlers_continuation() {
    for cancel in [false, true] {
        let probe = Arc::new(LimitsProbe {
            cancel,
            observed: Mutex::new(Vec::new()),
        });
        let script = FauxScript::new();
        script.set_responses(vec![
            FauxStep::text("first"),
            FauxStep::text("second"),
            FauxStep::text("third"),
        ]);
        let provider = FauxProvider::new(script);
        let h = AgentHarness::create(AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            provider_hooks: Some(probe.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
        let result = h.prompt_text("input", vec![]).await.unwrap();
        let HarnessRunOutcome::Completed { final_message, .. } = result.outcome else {
            panic!("unexpected run result")
        };
        let last = if cancel { "second" } else { "third" };
        assert!(serde_json::to_string(&final_message)
            .unwrap()
            .contains(last));
        let history = serde_json::to_string(
            &h.session()
                .find_entries(&EntryQuery::default())
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(history.matches("authorized").count(), 2);
        assert!(!history.contains("borrowed") && !history.contains("forged"));
        let mut expected = vec![(0, 0), (0, 1), (1, 0), (1, 1)];
        if !cancel {
            expected.extend([(2, 0), (2, 1)]);
        }
        assert_eq!(*probe.observed.lock().unwrap(), expected);
    }
}
