//! Replay of unsigned thinking blocks (e.g. Xiaomi MiMo's `/anthropic` endpoint)
//! through the real provider HTTP path, two turns including a tool call. Only an
//! explicit `compat.allowEmptySignature` opt-in preserves the thinking block.
#![cfg(feature = "providers")]

use rpi_ai::model::{AnthropicMessagesCompat, StreamingProtocolCompat};
use rpi_ai::providers::anthropic::AnthropicProvider;
use rpi_ai::{
    Api, Content, Context, Message, Model, Provider, Schema, SimpleStreamOptions, StopReason, Tool,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY: &str = "sk-ant-api03-synthetic-key";

fn tool(name: &str) -> Tool {
    Tool {
        name: name.into(),
        description: "synthetic tool".into(),
        parameters: Schema::new(
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        ),
        constrained_sampling: None,
    }
}

fn model(
    provider: &str,
    model_id: &str,
    base_url: String,
    allow_empty_signature: Option<bool>,
) -> Model {
    let mut model = Model::new(
        model_id,
        "synthetic",
        Api::AnthropicMessages,
        provider,
        base_url,
    );
    model.reasoning = true;
    model.max_tokens = 8192;
    let mut compat = AnthropicMessagesCompat::default();
    compat.allow_empty_signature = allow_empty_signature;
    model.compat = Some(StreamingProtocolCompat::AnthropicMessages(compat));
    model
}

fn sse(frames: &[(&str, String)]) -> String {
    frames
        .iter()
        .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
        .collect()
}

fn thinking_and_tool_use_stream() -> String {
    // What MiMo emits: a thinking block without any signature, then a tool call.
    sse(&[
        ("message_start", r#"{"type":"message_start","message":{"id":"msg_mimo","usage":{"input_tokens":1,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#.into()),
        ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#.into()),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"internal reasoning"}}"#.into()),
        ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#.into()),
        ("content_block_start", r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_1","name":"read","input":{}}}"#.into()),
        ("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}"#.into()),
        ("content_block_stop", r#"{"type":"content_block_stop","index":1}"#.into()),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":1,"output_tokens":2}}"#.into()),
        ("message_stop", r#"{"type":"message_stop"}"#.into()),
    ])
}

fn text_stream() -> String {
    sse(&[
        ("message_start", r#"{"type":"message_start","message":{"id":"msg_mimo_2","usage":{"input_tokens":1,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#.into()),
        ("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.into()),
        ("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}"#.into()),
        ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#.into()),
        ("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1,"output_tokens":1}}"#.into()),
        ("message_stop", r#"{"type":"message_stop"}"#.into()),
    ])
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> (BTreeMap<String, String>, Value) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    let (body_start, length) = loop {
        let count = socket.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "request ended before headers");
        request.extend_from_slice(&buffer[..count]);
        assert!(request.len() < 256 * 1024, "request unexpectedly large");
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            let head = std::str::from_utf8(&request[..end]).unwrap();
            assert!(head.starts_with("POST /v1/messages HTTP/1.1\r\n"));
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .expect("known-length JSON body")
                .1
                .trim()
                .parse::<usize>()
                .unwrap();
            break (end + 4, length);
        }
    };
    while request.len() < body_start + length {
        let count = socket.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "request ended before body");
        request.extend_from_slice(&buffer[..count]);
    }
    let body = serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
    let head = std::str::from_utf8(&request[..body_start - 4]).unwrap();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    (headers, body)
}

async fn respond(socket: &mut tokio::net::TcpStream, body: String) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

/// Run a thinking+tool-call turn, then replay it with the tool result. Returns
/// the two captured request bodies.
async fn run_two_turns(
    provider: &str,
    model_id: &str,
    allow_empty_signature: Option<bool>,
) -> (Value, Value) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let (_, first_body) = read_request(&mut first).await;
            respond(&mut first, thinking_and_tool_use_stream()).await;
            drop(first);

            let (mut second, _) = listener.accept().await.unwrap();
            let (_, second_body) = read_request(&mut second).await;
            respond(&mut second, text_stream()).await;
            (first_body, second_body)
        })
        .await
        .expect("loopback server timed out")
    });

    let model = model(
        provider,
        model_id,
        format!("http://{address}"),
        allow_empty_signature,
    );
    let provider = AnthropicProvider::with_models_without_env_api_key(
        Some(KEY.into()),
        reqwest::Client::builder().no_proxy().build().unwrap(),
        vec![model.clone()],
    );
    let opts = SimpleStreamOptions {
        timeout: Some(Duration::from_secs(5)),
        max_retries: Some(0),
        ..Default::default()
    };

    let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "read a file",
        0,
    ))]);
    context.tools = vec![tool("read")];
    let stream = provider.stream_simple(&model, &context, &opts).await;
    let first = tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("turn one timed out")
        .expect("turn one result");
    assert_eq!(first.stop_reason, StopReason::ToolUse);
    let thinking = first
        .content
        .iter()
        .find_map(|content| match content {
            Content::Thinking(thinking) => Some(thinking),
            _ => None,
        })
        .expect("streamed thinking block");
    assert!(
        thinking.thinking_signature.is_none(),
        "MiMo emits unsigned thinking: {:?}",
        thinking.thinking_signature
    );

    let result = rpi_ai::types::ToolResultMessage {
        role: Default::default(),
        tool_call_id: "call_1".into(),
        tool_name: "read".into(),
        content: vec![Content::text("file body")],
        details: None,
        usage: None,
        added_tool_names: vec![],
        is_error: false,
        timestamp: 0,
    };
    let mut replay = Context::new(vec![
        Message::User(rpi_ai::types::UserMessage::new("read a file", 0)),
        Message::Assistant(Box::new(first)),
        Message::ToolResult(Box::new(result)),
    ]);
    replay.tools = vec![tool("read")];
    let stream = provider.stream_simple(&model, &replay, &opts).await;
    let second = tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("turn two timed out")
        .expect("turn two result");
    assert_eq!(second.stop_reason, StopReason::Stop, "{second:?}");

    server.await.unwrap()
}

fn assistant_blocks(body: &Value) -> &Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("assistant message on the wire")["content"]
        .as_array()
        .expect("assistant blocks")
}

#[tokio::test]
async fn compatible_endpoint_with_capability_enabled_round_trips_unsigned_thinking() {
    let (_, second) = run_two_turns("mimo", "mimo-v2.6-pro", Some(true)).await;
    let blocks = assistant_blocks(&second);
    assert_eq!(
        blocks[0],
        json!({"type": "thinking", "thinking": "internal reasoning", "signature": ""}),
        "unsigned thinking replays as thinking with an empty signature: {blocks:?}"
    );
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["name"], "read");
}

#[tokio::test]
async fn first_party_anthropic_still_degrades_unsigned_thinking_to_text() {
    let (_, second) = run_two_turns("anthropic", "claude-haiku-4-5", None).await;
    let blocks = assistant_blocks(&second);
    assert_eq!(
        blocks[0],
        json!({"type": "text", "text": "internal reasoning"}),
        "real Anthropic rejects empty signatures: {blocks:?}"
    );
    assert_eq!(blocks[1]["type"], "tool_use");
}

#[tokio::test]
async fn custom_provider_alias_without_opt_in_keeps_the_text_fallback() {
    let (_, second) = run_two_turns("company-anthropic", "claude-haiku-4-5", None).await;
    let blocks = assistant_blocks(&second);
    assert_eq!(
        blocks[0],
        json!({"type": "text", "text": "internal reasoning"}),
        "a custom provider name does not enable empty-signature replay: {blocks:?}"
    );
    assert_eq!(blocks[1]["type"], "tool_use");
}
