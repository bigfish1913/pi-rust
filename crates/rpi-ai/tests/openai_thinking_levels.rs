#![cfg(feature = "providers")]

use rpi_ai::model::OpenaiCompletionsCompat;
use rpi_ai::providers::openai_completions::OpenAiCompletionsProvider;
use rpi_ai::providers::openai_responses::OpenAiResponsesProvider;
use rpi_ai::StreamingProtocolCompat;
use rpi_ai::{Api, Context, Model, Provider, SimpleStreamOptions, ThinkingLevel};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

async fn capture_request(
    mut model: Model,
    reasoning: Option<ThinkingLevel>,
    max_tokens: Option<u64>,
) -> Value {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    model.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let key = Some("fixture".into());
    let provider: Box<dyn Provider> = match model.api {
        Api::OpenaiResponses => Box::new(OpenAiResponsesProvider::with_models(
            "fixture",
            key,
            http,
            vec![],
        )),
        Api::OpenaiCompletions => Box::new(OpenAiCompletionsProvider::with_models(
            "fixture",
            key,
            http,
            vec![],
        )),
        _ => unreachable!(),
    };
    let options = SimpleStreamOptions {
        reasoning,
        max_tokens,
        max_retries: Some(0),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let stream = provider
            .stream_simple(&model, &Context::default(), &options)
            .await;
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut length = None;
        loop {
            let mut header = String::new();
            assert_ne!(reader.read_line(&mut header).await.unwrap(), 0);
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        reader
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        stream.result().await.unwrap();
        serde_json::from_slice(&body).unwrap()
    })
    .await
    .expect("timed out capturing the local OpenAI request")
}

async fn capture_effort(model: Model, reasoning: Option<ThinkingLevel>) -> Option<String> {
    let field = match model.api {
        Api::OpenaiResponses => "/reasoning/effort",
        Api::OpenaiCompletions => "/reasoning_effort",
        _ => unreachable!(),
    };
    capture_request(model, reasoning, None)
        .await
        .pointer(field)
        .map(|value| value.as_str().unwrap().to_owned())
}

#[tokio::test]
async fn shared_reasoning_fits_the_context_without_changing_a_pinned_request() {
    let mut model = Model::new("test", "Test", Api::OpenaiCompletions, "fixture", "");
    model.reasoning = true;
    model.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
        OpenaiCompletionsCompat {
            reasoning_counts_toward_max_tokens: Some(true),
            ..Default::default()
        },
    ));
    // Mirror the answer allowances resolved for custom chat models.
    for (window, answer, level, pinned, expected) in [
        (20_000, 4096, ThinkingLevel::High, None, 20_000),
        (2048, 2048, ThinkingLevel::High, None, 2048),
        (20_000, 4096, ThinkingLevel::Off, None, 4096),
        (20_000, 4096, ThinkingLevel::High, Some(1024), 1024),
        (32_768, 4096, ThinkingLevel::High, None, 20_480),
    ] {
        model.context_window = window;
        model.max_tokens = answer;
        let body = capture_request(model.clone(), Some(level), pinned).await;
        assert_eq!(body["max_completion_tokens"], expected, "{body}");
    }
}

#[tokio::test]
async fn openai_native_effort_is_sent_verbatim_only_for_declared_levels() {
    let ultra = ThinkingLevel::parse("ultra").unwrap();
    let persistent = ThinkingLevel::parse("persistent").unwrap();
    for api in [Api::OpenaiResponses, Api::OpenaiCompletions] {
        let mut model = Model::new("test", "Test", api, "fixture", "");
        model.reasoning = true;
        assert_eq!(capture_effort(model.clone(), None).await, None);
        assert_eq!(
            capture_effort(model.clone(), Some(ThinkingLevel::Max))
                .await
                .as_deref(),
            Some("high")
        );
        model.thinking_level_map = Some([(ultra, Some("other".into()))].into());
        assert_eq!(capture_effort(model.clone(), Some(ultra)).await, None);
        model.supported_thinking_levels = Some(vec![persistent, ultra, ThinkingLevel::Max]);
        for level in [ultra, persistent, ThinkingLevel::Max] {
            assert_eq!(
                capture_effort(model.clone(), Some(level)).await.as_deref(),
                Some(level.as_str())
            );
        }
        assert_eq!(
            capture_effort(model.clone(), Some(ThinkingLevel::High))
                .await
                .as_deref(),
            Some("persistent")
        );
        model.reasoning = false;
        assert_eq!(capture_effort(model, Some(persistent)).await, None);
    }
}
