use rpi_ai::{
    providers::faux::{FauxProvider, FauxScript, FauxStep},
    types::UserContent,
};
use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane},
    messages::create_custom_message,
    types::{AgentHarnessOptions, MessageDelivery, SendMessageOptions},
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Edits(Mutex<Vec<String>>);
impl rpi_ai::ProviderHooks for Edits {
    fn has_execution_hook(&self, kind: &str) -> bool {
        matches!(kind, "message_end_input" | "before_input")
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        mut event: Value,
        _: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            if kind == "before_input" {
                assert_eq!(event["value"], "edited user");
                self.0.lock().unwrap().push("policy".into());
                return Ok(None);
            }
            let msg = &mut event["message"];
            self.0
                .lock()
                .unwrap()
                .push(msg["role"].as_str().unwrap().into());
            if msg["role"] == "user" {
                msg["content"] = json!("edited user");
            } else {
                msg["content"][0]["text"] = json!("edited custom");
            }
            Ok(Some(msg.take()))
        })
    }
}
#[tokio::test]
async fn queued_and_idle_custom_text_are_edited_once_before_policy_and_persistence() {
    let script = FauxScript::new();
    script.set_responses(vec![FauxStep::factory(|ctx| {
        let wire = serde_json::to_string(&ctx.messages).unwrap();
        assert_eq!(wire.matches("edited custom").count(), 2, "{wire}");
        assert!(wire.contains("edited user") && wire.contains("internal notice"));
        rpi_ai::providers::faux::faux_assistant_message("done", rpi_ai::StopReason::Stop)
    })]);
    let provider = FauxProvider::new(script);
    let edits = Arc::new(Edits::default());
    let h = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        provider_hooks: Some(edits.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let custom = |name: &str, text: &str| {
        create_custom_message(
            name,
            UserContent::Text(text.into()),
            true,
            Some(json!({"id":7})),
            3,
        )
    };
    h.append_message(custom("rpi.internal", "internal notice"))
        .await
        .unwrap();
    h.append_message(custom("note", "first")).await.unwrap();
    h.send_message(
        custom("note", "queued"),
        SendMessageOptions {
            deliver_as: MessageDelivery::NextTurn,
            trigger_turn: None,
        },
    )
    .await
    .unwrap();
    let result = h.prompt_text("user", vec![]).await.unwrap();
    assert!(matches!(
        result.outcome,
        rpi_harness::agent_harness::HarnessRunOutcome::Completed { .. }
    ));
    assert_eq!(
        *edits.0.lock().unwrap(),
        ["custom", "custom", "user", "policy"]
    );
}

#[tokio::test]
async fn reaccepting_an_admitted_message_does_not_edit_it_again() {
    let edits = Arc::new(Edits::default());
    let h = AgentHarness::create(AgentHarnessOptions {
        provider_hooks: Some(edits.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let id = h
        .append_message(rpi_ai::UserMessage::new("original", 1).into())
        .await
        .unwrap();
    assert!(h.accept(&id).await.unwrap());
    assert_eq!(*edits.0.lock().unwrap(), ["user", "policy"]);
}
