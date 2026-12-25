use rpi_ai::provider::ProviderHookFuture;
use rpi_ai::{
    providers::faux::{FauxProvider, FauxScript},
    ProviderHooks, UserMessage,
};
use rpi_harness::{
    agent_harness::AgentHarness,
    session::types::{Entry, EntryQuery},
    types::AgentHarnessOptions,
};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

struct InputEditor;
impl ProviderHooks for InputEditor {
    fn has_execution_hook(&self, kind: &str) -> bool {
        kind == "message_end_input"
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        event: serde_json::Value,
        _signal: CancellationToken,
    ) -> ProviderHookFuture<'a, Result<Option<serde_json::Value>, String>> {
        Box::pin(async move {
            assert_eq!(kind, "message_end_input");
            assert_eq!(event["message"]["kind"], "user");
            let mut replacement = event["message"].clone();
            replacement["content"] = json!("edited once");
            Ok(Some(replacement))
        })
    }
}

#[tokio::test]
async fn input_editor_runs_before_direct_admission_and_persists_once() {
    let provider = FauxProvider::new(FauxScript::new());
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        provider_hooks: Some(Arc::new(InputEditor)),
        ..Default::default()
    })
    .await
    .unwrap();
    harness
        .append_message(UserMessage::new("original", 1).into())
        .await
        .unwrap();
    let entries = harness
        .session()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap();
    assert!(
        matches!(&entries[0], Entry::Message(entry) if entry.message == UserMessage::new("edited once", 1).into())
    );
}
