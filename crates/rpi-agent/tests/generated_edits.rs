//! Generated edits must stay in sync with events and returned history, even on failed batches.
#[path = "common/mod.rs"]
mod common;
use common::{
    assistant_text, assistant_tool_calls, base_config, mock_stream_fn, run_and_collect,
    tool_result_text, user_message,
};
use rpi_agent::{AgentContext, AgentEvent, AgentMessage, ToolExecutionMode};
use rpi_ai::{ProviderHooks, StopReason};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Editor {
    calls: Mutex<Vec<String>>,
    cancel: Option<CancellationToken>,
}
impl ProviderHooks for Editor {
    fn has_execution_hook(&self, kind: &str) -> bool {
        kind == "message_end_edit"
    }
    fn execution_hook<'a>(
        &'a self,
        kind: &'static str,
        mut event: Value,
        _: CancellationToken,
    ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            assert_eq!(kind, "message_end_edit");
            assert_eq!(event["sessionId"], "test");
            let message = &mut event["message"];
            let id = message["toolCallId"]
                .as_str()
                .unwrap_or("assistant")
                .to_owned();
            self.calls.lock().unwrap().push(id.clone());
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            if message["content"][0]["type"] == "text" {
                message["content"][0]["text"] = json!(format!("edited {id}"));
            }
            Ok(Some(message.take()))
        })
    }
}

#[tokio::test]
async fn final_edits_follow_source_order_and_keep_tool_failures() {
    use ToolExecutionMode::{Parallel, Sequential};
    for (mode, reason, second) in [
        (Sequential, StopReason::ToolUse, "b"),
        (Parallel, StopReason::ToolUse, "b"),
        (Parallel, StopReason::Length, "b"),
        (Parallel, StopReason::ToolUse, "a"),
    ] {
        let mut config = base_config();
        let editor = Arc::new(Editor::default());
        config.session_id = Some("test".into());
        config.provider_hooks = Some(editor.clone());
        config.tool_execution = mode;
        let script = mock_stream_fn(vec![
            assistant_tool_calls(
                vec![("a", "unknown", json!({})), (second, "unknown", json!({}))],
                reason,
            ),
            assistant_text("done", StopReason::Stop),
        ]);
        let (events, history) = run_and_collect(
            vec![user_message("unchanged")],
            AgentContext::default(),
            config,
            script,
        )
        .await;
        assert_eq!(
            *editor.calls.lock().unwrap(),
            ["assistant", "a", second, "assistant"]
        );
        let ends: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageEnd { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ends, history);
        assert!(
            matches!(events.last(), Some(AgentEvent::AgentEnd { messages }) if *messages == history)
        );
        let results = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::TurnEnd { tool_results, .. } => Some(tool_results),
                _ => None,
            })
            .unwrap();
        assert_eq!(results.len(), 2);
        for (result, id) in results.iter().zip(["a", second]) {
            assert_eq!(result.tool_call_id, id);
            assert!(result.is_error);
            assert_eq!(tool_result_text(result), format!("edited {id}"));
        }
        assert_eq!(
            history.last().unwrap().as_assistant().unwrap().content,
            assistant_text("edited assistant", StopReason::Stop).content
        );
    }
}

#[tokio::test]
async fn cancellation_during_an_editor_discards_its_reply() {
    let mut config = base_config();
    let editor = Arc::new(Editor {
        cancel: Some(config.signal.clone()),
        ..Default::default()
    });
    config.provider_hooks = Some(editor.clone());
    config.session_id = Some("test".into());
    let original = assistant_text("original", StopReason::Stop);
    let (events, _) = run_and_collect(
        vec![user_message("hi")],
        AgentContext::default(),
        config,
        mock_stream_fn(vec![original.clone()]),
    )
    .await;
    assert_eq!(*editor.calls.lock().unwrap(), ["assistant"]);
    assert!(events.iter().any(|event| matches!(event,AgentEvent::MessageEnd { message: AgentMessage::Assistant(message), .. } if **message == original)));
}
