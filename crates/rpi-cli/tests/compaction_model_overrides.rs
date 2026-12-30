//! Verify per-model settings through a real compaction request to a loopback provider.
use std::{sync::Arc, time::Duration};

use rpi_agent::AgentMessage;
use rpi_ai::providers::anthropic::AnthropicProvider;
use rpi_ai::types::{Api, AssistantMessage, Content, StopReason, UserContent, UserMessage};
use rpi_ai::Model;
use rpi_cli::settings::Settings;
use rpi_harness::agent_harness::{AgentHarness, AgentLane, CompactionOutcome};
use rpi_harness::session::types::Entry;
use rpi_harness::types::AgentHarnessOptions;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn request_body(socket: &mut tokio::net::TcpStream) -> Value {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0);
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(index) = bytes.windows(4).position(|value| value == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..header_end]);
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    while bytes.len() < header_end + length {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0);
        bytes.extend_from_slice(&chunk[..count]);
    }
    serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap()
}

async fn compact_with_model_override(summary: Option<&str>) -> CompactionOutcome {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let summary = summary.map(str::to_owned);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = request_body(&mut socket).await;
        let mut frames = vec![json!({
            "type": "message_start",
            "message": {"id": "fixture", "usage": {"input_tokens": 12, "output_tokens": 0}},
        })];
        if let Some(text) = summary {
            frames.extend([
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                json!({"type":"content_block_stop","index":0}),
            ]);
        }
        frames.push(json!({"type":"message_stop"}));
        let body: String = frames
            .iter()
            .map(|frame| {
                format!(
                    "event: {}\ndata: {frame}\n\n",
                    frame["type"].as_str().unwrap()
                )
            })
            .collect();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        request
    });

    let mut model = Model::new(
        "fixture",
        "fixture",
        Api::AnthropicMessages,
        "anthropic",
        format!("http://{address}/v1"),
    );
    model.context_window = 32_768;
    model.max_tokens = 1024;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let provider = Arc::new(AnthropicProvider::with_models(
        Some("fixture-only".into()),
        http,
        vec![model.clone()],
    ));
    let settings: Settings = serde_json::from_value(json!({"compaction": {
        "reserveTokens": 512,
        "modelOverrides": {"anthropic/fixture": {"reserveTokens": 0, "keepRecentTokens": 0}}
    }}))
    .unwrap();
    let harness = AgentHarness::create(AgentHarnessOptions {
        model,
        models: vec![provider],
        compaction: settings.compaction_settings(),
        ..Default::default()
    })
    .await
    .unwrap();
    harness.set_compaction_model_overrides(settings.compaction_model_overrides());
    let user = |text: &str| AgentMessage::User(UserMessage::new(UserContent::Text(text.into()), 0));
    harness
        .append_message(user("old details to retain"))
        .await
        .unwrap();
    let mut assistant = AssistantMessage::empty(Api::AnthropicMessages, "anthropic", "fixture", 0);
    assistant.stop_reason = StopReason::Stop;
    assistant.content = vec![Content::text("old reply")];
    harness
        .append_message(AgentMessage::Assistant(std::sync::Arc::new(assistant)))
        .await
        .unwrap();
    let source_leaf = harness.append_message(user("new question")).await.unwrap();

    let result = tokio::time::timeout(Duration::from_secs(10), harness.compact(None))
        .await
        .unwrap()
        .unwrap();
    let request = server.await.unwrap();
    assert_eq!(request["max_tokens"], 409);
    assert!(request["messages"]
        .to_string()
        .contains("old details to retain"));
    if matches!(result.outcome, CompactionOutcome::Failed { .. }) {
        assert_eq!(
            harness.get_leaf_id().await.unwrap().as_deref(),
            Some(source_leaf.as_str())
        );
    }
    result.outcome
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_model_reserve_uses_the_global_request_budget() {
    let outcome = compact_with_model_override(Some("Preserved the old details.")).await;
    let CompactionOutcome::Completed {
        entry: Entry::Compaction(entry),
        ..
    } = outcome
    else {
        panic!("unexpected compaction outcome: {outcome:?}");
    };
    assert_eq!(entry.summary, "Preserved the old details.");
    assert_eq!(entry.retained_tail.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_summary_cannot_replace_the_live_context() {
    let outcome = compact_with_model_override(None).await;
    assert!(
        matches!(
            &outcome,
            CompactionOutcome::Failed { error, .. } if error.message.contains("empty summary")
        ),
        "{outcome:?}"
    );
}
