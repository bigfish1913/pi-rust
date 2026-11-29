use rpi_ai::providers::anthropic::sse::SseEventStream;
use rpi_ai::types::{Api, AssistantMessage, StopReason};
use rpi_harness::compaction::is_retryable_assistant_error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

async fn retry_decision(body: &'static [u8], complete_events: usize) -> (String, bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        socket.write_all(body).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap()
        .get(format!("http://{address}"))
        .send()
        .await
        .unwrap();
    let mut stream = SseEventStream::new(response, CancellationToken::new());
    for _ in 0..complete_events {
        assert!(stream.next_event().await.unwrap().is_some());
    }
    let error = stream.next_event().await.unwrap_err().to_string();
    server.await.unwrap();
    let mut message = AssistantMessage::empty(Api::Faux, "fixture", "fixture", 0);
    message.stop_reason = StopReason::Error;
    message.error_message = Some(error.clone());
    (error, is_retryable_assistant_error(&message))
}

#[tokio::test]
async fn interrupted_chunk_is_retryable() {
    let (error, retry) = retry_decision(b"A\r\ndata: ok\n\n\r\n30\r\ndata: partial", 1).await;
    assert!(retry, "{error}");
}

#[tokio::test]
async fn malformed_chunk_is_not_retryable() {
    let (error, retry) = retry_decision(b"ZZ\r\n", 0).await;
    assert!(error.contains("missing size digit"), "{error}");
    assert!(!retry, "{error}");
}
