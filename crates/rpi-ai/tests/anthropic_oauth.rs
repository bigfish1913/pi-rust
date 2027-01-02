//! End-to-end Anthropic OAuth token consumption through the provider HTTP path.
#![cfg(feature = "providers")]

use rpi_ai::model::{AnthropicMessagesCompat, StreamingProtocolCompat};
use rpi_ai::providers::anthropic::AnthropicProvider;
use rpi_ai::{
    Api, Content, Context, Message, Model, Provider, Schema, SimpleStreamOptions, StopReason, Tool,
};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OAUTH_KEY: &str = "sk-ant-oat01-synthetic-token";
const API_KEY: &str = "sk-ant-api03-synthetic-key";
const IDENTITY_PROMPT: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CLAUDE_CODE_AGENT: &str = "claude-cli/2.1.322";

fn tool(name: &str) -> Tool {
    Tool {
        name: name.into(),
        description: "synthetic tool".into(),
        parameters: Schema::new(serde_json::json!({"type": "object", "properties": {}})),
        constrained_sampling: None,
    }
}

fn model(base_url: String) -> Model {
    let mut model = Model::new(
        "claude-haiku-4-5",
        "synthetic",
        Api::AnthropicMessages,
        "anthropic",
        base_url,
    );
    model.compat = Some(StreamingProtocolCompat::AnthropicMessages(
        AnthropicMessagesCompat::default(),
    ));
    model
}

/// Minimal Anthropic SSE stream that returns one `tool_use` block with the
/// given wire name, mirroring what an OAuth request produces in the wild.
fn sse_tool_use(name: &str) -> String {
    let frames = [
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_oauth","usage":{"input_tokens":1,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        ),
        (
            "content_block_start",
            &format!(
                r#"{{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"toolu_oauth","name":"{name}","input":{{}}}}}}"#
            ),
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":1,"output_tokens":1}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ];
    frames
        .iter()
        .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
        .collect()
}

struct Captured {
    headers: BTreeMap<String, String>,
    body: serde_json::Value,
}

async fn capture(
    provider_key: Option<&str>,
    opts: SimpleStreamOptions,
    response_tool_name: &str,
) -> (Captured, rpi_ai::types::AssistantMessage) {
    let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "use the read tool",
        0,
    ))]);
    context.system_prompt = Some("be brief".into());
    context.tools = vec![tool("read"), tool("glob")];
    capture_context(provider_key, opts, response_tool_name, context).await
}

async fn capture_context(
    provider_key: Option<&str>,
    opts: SimpleStreamOptions,
    response_tool_name: &str,
    context: Context,
) -> (Captured, rpi_ai::types::AssistantMessage) {
    capture_context_with_model_headers(provider_key, opts, response_tool_name, context, None).await
}

async fn capture_context_with_model_headers(
    provider_key: Option<&str>,
    opts: SimpleStreamOptions,
    response_tool_name: &str,
    context: Context,
    model_headers: Option<BTreeMap<String, String>>,
) -> (Captured, rpi_ai::types::AssistantMessage) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sse = sse_tool_use(response_tool_name);
    let server = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async move {
            let (mut socket, _) = listener.accept().await.unwrap();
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
                        .expect("reqwest sends a known-length JSON body")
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
            let head = std::str::from_utf8(&request[..body_start - 4]).unwrap();
            let headers = head
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
                .collect::<BTreeMap<_, _>>();
            let body =
                serde_json::from_slice(&request[body_start..body_start + length]).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            Captured { headers, body }
        })
        .await
        .expect("loopback capture timed out")
    });

    let mut model = model(format!("http://{address}"));
    model.headers = model_headers;
    let provider = AnthropicProvider::with_models_without_env_api_key(
        provider_key.map(str::to_string),
        reqwest::Client::builder().no_proxy().build().unwrap(),
        vec![model.clone()],
    );
    let stream = provider.stream_simple(&model, &context, &opts).await;
    let terminal = tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("provider did not finish")
        .expect("terminal result");
    let captured = server.await.unwrap();
    (captured, terminal)
}

async fn terminal_without_request(
    provider_key: Option<&str>,
    opts: SimpleStreamOptions,
    context: Context,
) -> rpi_ai::types::AssistantMessage {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let model = model(format!("http://{address}"));
    let provider = AnthropicProvider::with_models_without_env_api_key(
        provider_key.map(str::to_string),
        reqwest::Client::builder().no_proxy().build().unwrap(),
        vec![model.clone()],
    );
    let stream = provider.stream_simple(&model, &context, &opts).await;
    let terminal = tokio::time::timeout(Duration::from_secs(10), stream.result())
        .await
        .expect("provider did not finish")
        .expect("terminal result");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "request must fail before any transport connection"
    );
    terminal
}

fn base_opts() -> SimpleStreamOptions {
    SimpleStreamOptions {
        timeout: Some(Duration::from_secs(5)),
        max_retries: Some(0),
        ..Default::default()
    }
}

fn tool_call_name(result: &rpi_ai::types::AssistantMessage) -> Option<&str> {
    result.content.iter().find_map(|content| match content {
        Content::ToolCall(call) => Some(call.name.as_str()),
        _ => None,
    })
}

#[tokio::test]
async fn oauth_key_uses_claude_code_identity_and_restores_declared_tool_names() {
    let mut opts = base_opts();
    opts.api_key = Some(OAUTH_KEY.into());
    let (captured, terminal) = capture(None, opts, "Read").await;

    assert_eq!(
        captured.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-ant-oat01-synthetic-token")
    );
    assert!(
        !captured.headers.contains_key("x-api-key"),
        "OAuth requests never send x-api-key: {:?}",
        captured.headers
    );
    assert_eq!(
        captured.headers.get("user-agent").map(String::as_str),
        Some(CLAUDE_CODE_AGENT)
    );
    assert_eq!(
        captured.headers.get("x-app").map(String::as_str),
        Some("cli")
    );
    assert_eq!(
        captured.headers.get("anthropic-beta").map(String::as_str),
        Some("claude-code-20250219,oauth-2025-04-20")
    );

    let body = &captured.body;
    assert_eq!(body["system"][0]["text"], IDENTITY_PROMPT);
    assert_eq!(body["system"][1]["text"], "be brief");
    let tool_names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"Read"), "{tool_names:?}");
    assert!(tool_names.contains(&"Glob"), "{tool_names:?}");

    assert_eq!(terminal.stop_reason, StopReason::ToolUse);
    assert_eq!(
        tool_call_name(&terminal),
        Some("read"),
        "wire casing maps back to the declared tool name"
    );
}

#[tokio::test]
async fn stored_oauth_bearer_header_enables_the_oauth_identity_without_a_key() {
    let mut opts = base_opts();
    opts.headers = Some(BTreeMap::from([(
        "Authorization".into(),
        format!("Bearer {OAUTH_KEY}"),
    )]));
    let (captured, terminal) = capture(None, opts, "Read").await;

    assert_eq!(
        captured.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-ant-oat01-synthetic-token")
    );
    assert!(!captured.headers.contains_key("x-api-key"));
    assert_eq!(
        captured.headers.get("user-agent").map(String::as_str),
        Some(CLAUDE_CODE_AGENT)
    );
    assert_eq!(captured.body["system"][0]["text"], IDENTITY_PROMPT);
    assert_eq!(tool_call_name(&terminal), Some("read"));
}

#[tokio::test]
async fn api_keys_keep_the_existing_request_identity() {
    let (captured, terminal) = capture(Some(API_KEY), base_opts(), "read").await;

    assert_eq!(
        captured.headers.get("x-api-key").map(String::as_str),
        Some(API_KEY)
    );
    assert!(!captured.headers.contains_key("authorization"));
    assert_eq!(
        captured.headers.get("user-agent").map(String::as_str),
        Some("curl/8.0")
    );
    assert!(!captured.headers.contains_key("x-app"));
    let beta = captured
        .headers
        .get("anthropic-beta")
        .map(String::as_str)
        .unwrap_or_default();
    assert!(!beta.contains("oauth-2025-04-20"), "{beta}");
    assert!(!beta.contains("claude-code-20250219"), "{beta}");
    assert_eq!(captured.body["system"][0]["text"], "be brief");
    assert!(captured.body["system"].as_array().unwrap().len() == 1);
    let tool_names: Vec<&str> = captured.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"read"), "{tool_names:?}");
    assert_eq!(terminal.stop_reason, StopReason::ToolUse);
    assert_eq!(tool_call_name(&terminal), Some("read"));
}

fn nested_tool_reference(body: &serde_json::Value) -> Option<String> {
    body["messages"]
        .as_array()?
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find_map(|block| {
            (block["type"] == "tool_result")
                .then(|| block["content"].as_array())
                .flatten()
                .and_then(|content| {
                    content
                        .iter()
                        .find(|inner| inner["type"] == "tool_reference")
                        .and_then(|inner| inner["tool_name"].as_str())
                        .map(str::to_string)
                })
        })
}

#[tokio::test]
async fn oauth_rewrites_nested_tool_references_and_api_keys_keep_declared_names() {
    let result = rpi_ai::types::ToolResultMessage {
        role: Default::default(),
        tool_call_id: "call".into(),
        tool_name: "loader".into(),
        content: vec![Content::text("loaded")],
        details: None,
        usage: None,
        added_tool_names: vec!["read".into()],
        is_error: false,
        timestamp: 0,
    };
    let mut context = Context::new(vec![
        Message::User(rpi_ai::types::UserMessage::new("load the read tool", 0)),
        Message::ToolResult(Box::new(result)),
    ]);
    context.tools = vec![tool("read"), tool("glob")];

    let mut oauth_opts = base_opts();
    oauth_opts.api_key = Some(OAUTH_KEY.into());
    let (captured, _) = capture_context(None, oauth_opts, "Read", context.clone()).await;
    let tool_names: Vec<&str> = captured.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"Read"), "{tool_names:?}");
    assert_eq!(
        nested_tool_reference(&captured.body).as_deref(),
        Some("Read"),
        "the nested tool reference must match the OAuth declaration"
    );

    let (captured_api, _) = capture_context(Some(API_KEY), base_opts(), "read", context).await;
    let tool_names: Vec<&str> = captured_api.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"read"), "{tool_names:?}");
    assert_eq!(
        nested_tool_reference(&captured_api.body).as_deref(),
        Some("read"),
        "API-key requests keep the declared tool name"
    );
}

#[tokio::test]
async fn oauth_restores_exact_declared_tool_name_in_both_declaration_orders() {
    for tools in [
        vec![tool("lookup"), tool("Lookup")],
        vec![tool("Lookup"), tool("lookup")],
    ] {
        let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
            "look up", 0,
        ))]);
        context.tools = tools;
        let mut opts = base_opts();
        opts.api_key = Some(OAUTH_KEY.into());
        let (captured, terminal) = capture_context(None, opts, "Lookup", context).await;
        let tool_names: Vec<&str> = captured.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(tool_names.contains(&"lookup"), "{tool_names:?}");
        assert!(tool_names.contains(&"Lookup"), "{tool_names:?}");
        assert_eq!(
            tool_call_name(&terminal),
            Some("Lookup"),
            "an exact wire match must restore the exact declared name"
        );
    }
}

#[tokio::test]
async fn oauth_leaves_ambiguous_wire_tool_name_unmapped() {
    let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "look up", 0,
    ))]);
    context.tools = vec![tool("lookup"), tool("Lookup")];
    let mut opts = base_opts();
    opts.api_key = Some(OAUTH_KEY.into());
    let (_, terminal) = capture_context(None, opts, "LOOKUP", context).await;
    assert_eq!(
        tool_call_name(&terminal),
        Some("LOOKUP"),
        "an ambiguous wire name must not resolve to either declared tool"
    );
}

#[tokio::test]
async fn oauth_rejects_tool_name_collisions_in_both_declaration_orders() {
    for tools in [
        vec![tool("read"), tool("Read")],
        vec![tool("Read"), tool("read")],
    ] {
        let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
            "use a tool",
            0,
        ))]);
        context.tools = tools;
        let mut opts = base_opts();
        opts.api_key = Some(OAUTH_KEY.into());
        let terminal = terminal_without_request(None, opts, context).await;
        assert_eq!(terminal.stop_reason, StopReason::Error);
        let message = terminal.error_message.as_deref().unwrap_or_default();
        assert!(
            message.contains("Conflicting Anthropic OAuth tool names")
                && message.contains("`Read`"),
            "clear collision error expected, got {message:?}"
        );
    }
}

#[tokio::test]
async fn oauth_round_trips_a_single_canonical_tool_name() {
    let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "use read", 0,
    ))]);
    context.tools = vec![tool("read")];
    let mut opts = base_opts();
    opts.api_key = Some(OAUTH_KEY.into());
    let (captured, terminal) = capture_context(None, opts, "Read", context).await;
    let names: Vec<&str> = captured.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Read"]);
    assert_eq!(terminal.stop_reason, StopReason::ToolUse);
    assert_eq!(tool_call_name(&terminal), Some("read"));
}

#[tokio::test]
async fn api_keys_keep_distinct_case_tools_without_collision() {
    for tools in [
        vec![tool("read"), tool("Read")],
        vec![tool("Read"), tool("read")],
    ] {
        let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
            "use a tool",
            0,
        ))]);
        context.tools = tools;
        let (captured, terminal) =
            capture_context(Some(API_KEY), base_opts(), "Read", context).await;
        let mut names: Vec<&str> = captured.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["Read", "read"]);
        assert_eq!(terminal.stop_reason, StopReason::ToolUse);
        assert_eq!(tool_call_name(&terminal), Some("Read"));
    }
}

#[tokio::test]
async fn oauth_round_trips_canonical_tool_with_duplicate_declarations() {
    let mut context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "use read", 0,
    ))]);
    context.tools = vec![tool("read"), tool("read")];
    let mut opts = base_opts();
    opts.api_key = Some(OAUTH_KEY.into());
    let (captured, terminal) = capture_context(None, opts, "Read", context).await;
    let names: Vec<&str> = captured.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Read"]);
    assert_eq!(terminal.stop_reason, StopReason::ToolUse);
    assert_eq!(tool_call_name(&terminal), Some("read"));
}

#[tokio::test]
async fn oauth_identity_headers_and_betas_survive_caller_headers() {
    let model_headers = BTreeMap::from([
        (
            "anthropic-beta".to_string(),
            "caller-model-beta".to_string(),
        ),
        ("user-agent".to_string(), "caller-model-agent".to_string()),
        ("x-app".to_string(), "caller-model-app".to_string()),
    ]);
    let request_headers = BTreeMap::from([
        (
            "Anthropic-Beta".to_string(),
            "caller-request-beta".to_string(),
        ),
        ("User-Agent".to_string(), "caller-request-agent".to_string()),
        ("X-App".to_string(), "caller-request-app".to_string()),
    ]);

    let mut oauth_opts = base_opts();
    oauth_opts.api_key = Some(OAUTH_KEY.into());
    oauth_opts.headers = Some(request_headers);
    let context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "hi", 0,
    ))]);
    let (captured, _) = capture_context_with_model_headers(
        None,
        oauth_opts,
        "Read",
        context.clone(),
        Some(model_headers.clone()),
    )
    .await;
    assert_eq!(
        captured.headers.get("user-agent").map(String::as_str),
        Some(CLAUDE_CODE_AGENT)
    );
    assert_eq!(
        captured.headers.get("x-app").map(String::as_str),
        Some("cli")
    );
    let beta = captured
        .headers
        .get("anthropic-beta")
        .map(String::as_str)
        .unwrap_or_default();
    assert!(beta.contains("claude-code-20250219"), "{beta}");
    assert!(beta.contains("oauth-2025-04-20"), "{beta}");

    let (api_captured, _) = capture_context_with_model_headers(
        Some(API_KEY),
        base_opts(),
        "read",
        context,
        Some(model_headers),
    )
    .await;
    assert_eq!(
        api_captured.headers.get("user-agent").map(String::as_str),
        Some("caller-model-agent")
    );
    assert_eq!(
        api_captured
            .headers
            .get("anthropic-beta")
            .map(String::as_str),
        Some("caller-model-beta")
    );
}

#[tokio::test]
async fn oauth_drops_mixed_case_affinity_headers_but_api_keys_keep_them() {
    let context = Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "use a tool",
        0,
    ))]);
    let model_headers = BTreeMap::from([(
        "X-Session-Affinity".to_string(),
        "affinity-model".to_string(),
    )]);
    let request_headers = BTreeMap::from([(
        "x-SeSsIoN-aFfInItY".to_string(),
        "affinity-request".to_string(),
    )]);

    let mut oauth_opts = base_opts();
    oauth_opts.api_key = Some(OAUTH_KEY.into());
    oauth_opts.headers = Some(request_headers.clone());
    let (captured, _) = capture_context_with_model_headers(
        None,
        oauth_opts,
        "Read",
        context.clone(),
        Some(model_headers.clone()),
    )
    .await;
    assert!(
        !captured.headers.contains_key("x-session-affinity"),
        "OAuth requests must not send a caller-supplied affinity header: {:?}",
        captured.headers
    );

    let mut api_opts = base_opts();
    api_opts.headers = Some(request_headers);
    let (captured_api, _) = capture_context_with_model_headers(
        Some(API_KEY),
        api_opts,
        "read",
        context,
        Some(model_headers),
    )
    .await;
    assert_eq!(
        captured_api
            .headers
            .get("x-session-affinity")
            .map(String::as_str),
        Some("affinity-request"),
        "API-key requests keep a caller-supplied affinity header: {:?}",
        captured_api.headers
    );
}
