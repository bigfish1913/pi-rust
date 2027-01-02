#[path = "common/mod.rs"]
mod common;
use common::{assistant_text, base_config, mock_stream_fn, run_and_collect, user_message};
use rpi_agent::{AgentContext, AgentEvent, AgentMessage};
use rpi_ai::{AssistantMessage, StopReason};
use std::sync::{Arc, Mutex};

fn rejected(text: &str) -> AssistantMessage {
    let model = common::mock_model();
    AssistantMessage::terminal(
        model.api,
        model.provider,
        model.id,
        StopReason::Error,
        text,
        0,
    )
}

async fn run(script: Vec<AssistantMessage>) -> (Vec<usize>, Vec<AgentEvent>, Vec<AgentMessage>) {
    let stream = mock_stream_fn(script);
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let seen = sizes.clone();
    let provider = rpi_agent::stream_fn(move |model, ctx, opts| {
        seen.lock()
            .unwrap()
            .push(rpi_ai::request_budget::json_bytes(ctx));
        stream(model, ctx, opts)
    });
    let context = AgentContext {
        messages: vec![user_message("x".repeat(8000))],
        ..Default::default()
    };
    let (events, messages) = run_and_collect(
        vec![user_message("continue")],
        context,
        base_config(),
        provider,
    )
    .await;
    let sizes = sizes.lock().unwrap().clone();
    (sizes, events, messages)
}

#[tokio::test]
async fn retry_once_on_body_rejection_with_one_assistant_lifecycle() {
    for status in [
        "http error 413: oversized",
        "HTTP 413 Payload Too Large",
        "413",
        "Acme request failed: HTTP 413: oversized",
        "Acme API error (413): oversized",
        "OpenAI Codex request failed: HTTP 413 too large",
        "http error 400: request body too large",
    ] {
        let (sizes, events, messages) = run(vec![
            rejected(status),
            assistant_text("ok", StopReason::Stop),
        ])
        .await;
        assert_eq!(sizes.len(), 2);
        assert!(sizes[1] < sizes[0]);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    e,
                    AgentEvent::MessageStart {
                        message: AgentMessage::Assistant(_),
                        ..
                    }
                ))
                .count(),
            1
        );
        assert_eq!(
            messages.last().unwrap().as_assistant().unwrap().stop_reason,
            StopReason::Stop
        );
    }
}

#[tokio::test]
async fn no_third_attempt_or_policy_replay() {
    let (sizes, _, messages) = run(vec![
        rejected("http error 413: first"),
        rejected("http error 413: second"),
    ])
    .await;
    assert_eq!(sizes.len(), 2);
    assert_eq!(
        messages
            .last()
            .unwrap()
            .as_assistant()
            .unwrap()
            .error_message
            .as_deref(),
        Some(rpi_ai::request_budget::SIZE_ADVICE)
    );
    for text in [
        "Extension rejected request: http error 413: forbidden",
        "http error 401: bad key",
        "http error 401: upstream API error (413): quoted example",
        "http error 429: nested request failed: HTTP 413 too large",
        "401 upstream API error (413): quoted example",
        "HTTP 4130: unrelated",
        "http error 429: rate limit",
    ] {
        let (sizes, _, messages) = run(vec![rejected(text)]).await;
        assert_eq!(sizes.len(), 1, "{text}");
        assert_eq!(
            messages
                .last()
                .unwrap()
                .as_assistant()
                .unwrap()
                .error_message
                .as_deref(),
            Some(text)
        );
    }
}

#[tokio::test]
async fn never_replay_partial_output() {
    let mut error = rejected("http error 413: gateway");
    error
        .content
        .push(rpi_ai::Content::text("already generated"));
    let (sizes, _, messages) = run(vec![error]).await;
    assert_eq!(sizes.len(), 1);
    assert_eq!(
        messages.last().unwrap().as_assistant().unwrap().stop_reason,
        StopReason::Error
    );
}
