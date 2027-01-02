//! Prepare replayable provider requests and bound HTTP error diagnostics.
use std::time::{Duration, Instant};

const HTTP_ERROR_BODY_LIMIT: usize = 16 * 1024;

pub(super) struct PreparedJsonRequest {
    client: reqwest::Client,
    request: reqwest::Request,
}

#[derive(Default)]
pub(super) struct PreparedJsonRequestDiagnostics {
    pub(super) json_serialize_ns: u64,
    pub(super) request_build_ns: u64,
}

impl PreparedJsonRequestDiagnostics {
    fn elapsed(started: Instant) -> u64 {
        started.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }
}

impl PreparedJsonRequest {
    pub(super) fn new<T: serde::Serialize + ?Sized>(
        builder: reqwest::RequestBuilder,
        body: &T,
    ) -> Result<Self, reqwest::Error> {
        Self::new_with_diagnostics(builder, body, None)
    }

    pub(super) fn new_with_diagnostics<T: serde::Serialize + ?Sized>(
        builder: reqwest::RequestBuilder,
        body: &T,
        mut diagnostics: Option<&mut PreparedJsonRequestDiagnostics>,
    ) -> Result<Self, reqwest::Error> {
        let builder = if let Some(diagnostics) = diagnostics.as_deref_mut() {
            let started = Instant::now();
            let builder = builder.json(body);
            diagnostics.json_serialize_ns = PreparedJsonRequestDiagnostics::elapsed(started);
            builder
        } else {
            builder.json(body)
        };
        let build_started = diagnostics.as_ref().map(|_| Instant::now());
        let (client, request) = builder.build_split();
        if let (Some(diagnostics), Some(started)) = (diagnostics, build_started) {
            diagnostics.request_build_ns = PreparedJsonRequestDiagnostics::elapsed(started);
        }
        Ok(Self {
            client,
            request: request?,
        })
    }

    pub(super) fn new_body(
        builder: reqwest::RequestBuilder,
        body: Vec<u8>,
        add_json_content_type: bool,
    ) -> Result<Self, reqwest::Error> {
        let builder = if add_json_content_type {
            builder.header(reqwest::header::CONTENT_TYPE, "application/json")
        } else {
            builder
        };
        let (client, request) = builder.body(body).build_split();
        Ok(Self {
            client,
            request: request?,
        })
    }

    pub(super) fn body_len(&self) -> Option<usize> {
        self.request.body()?.as_bytes().map(|body| body.len())
    }

    pub(super) async fn send(
        &self,
        idle_timeout: Option<Duration>,
        max_bytes: usize,
    ) -> Result<reqwest::Response, crate::AiError> {
        // Verify the final bytes even if protocol-specific formatting or a
        // payload hook grew the request beyond the context estimate.
        if self.body_len().is_some_and(|size| size > max_bytes) {
            return Err(crate::AiError::Provider {
                code: "request_too_large".into(),
                message: crate::request_budget::SIZE_ADVICE.into(),
            });
        }
        let request = self
            .request
            .try_clone()
            .ok_or_else(|| crate::AiError::Provider {
                code: "request_not_replayable".into(),
                message: "encoded JSON request is not replayable".into(),
            })?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(transport_error)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(read_http_error(response, idle_timeout).await)
        }
    }
}

/// Keep the status and any diagnostic text already received even if the
/// response body stalls, exceeds the limit, or ends with a transport error.
async fn read_http_error(
    mut response: reqwest::Response,
    idle_timeout: Option<Duration>,
) -> crate::AiError {
    let status = Some(response.status().as_u16());
    let mut body = Vec::new();
    let note = loop {
        let next_chunk = async {
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if chunk.is_empty() => continue,
                    result => break result,
                }
            }
        };
        let result = match idle_timeout {
            Some(duration) => match tokio::time::timeout(duration, next_chunk).await {
                Ok(result) => result,
                Err(_) => break Some(format!("HTTP error body idle timeout after {duration:?}")),
            },
            None => next_chunk.await,
        };
        let chunk = match result {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break None,
            Err(error) => {
                let error = error.without_url();
                break Some(format!("error reading HTTP error body: {error}"));
            }
        };
        let remaining = HTTP_ERROR_BODY_LIMIT - body.len();
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            break Some(format!(
                "HTTP error body truncated after {HTTP_ERROR_BODY_LIMIT} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    };

    let mut message = String::from_utf8(body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if let Some(note) = note {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push('[');
        message.push_str(&note);
        message.push(']');
    }
    crate::AiError::Http { status, message }
}

/// Keep actionable transport diagnostics without copying endpoint credentials,
/// query strings, request headers, or arbitrary source-error text into events.
fn transport_error(error: reqwest::Error) -> crate::AiError {
    use std::error::Error;
    use std::fmt::Write;

    let error = error.without_url();
    let mut message = format!(
        "http transport error (connect={}, timed_out={}, request={}, body={}): {}",
        error.is_connect(),
        error.is_timeout(),
        error.is_request(),
        error.is_body(),
        error,
    );
    let mut source = error.source();
    // Only typed OS causes are retained. Generic source Display/Debug can
    // contain arbitrary provider/proxy URLs or credentials; do not stringify it.
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            let _ = write!(
                message,
                "; io_kind={:?}, os_error={:?}",
                io.kind(),
                io.raw_os_error()
            );
        }
        source = cause.source();
    }
    crate::AiError::Http {
        status: None,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    async fn http_error_fixture(
        status: u16,
        body: Vec<u8>,
        missing_bytes: usize,
        hold_open: bool,
    ) -> (PreparedJsonRequest, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            loop {
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let headers = format!(
                "HTTP/1.1 {status} Fixture Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() + missing_bytes,
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            if hold_open {
                std::future::pending::<()>().await;
            }
            socket.shutdown().await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = PreparedJsonRequest::new_body(
            client
                .get(format!("http://{address}/"))
                .timeout(Duration::from_secs(5)),
            Vec::new(),
            false,
        )
        .unwrap();
        (request, server)
    }

    #[tokio::test]
    async fn http_error_body_preserves_complete_text_at_the_limit() {
        let body = "é".repeat(HTTP_ERROR_BODY_LIMIT / 2);
        let (request, server) = http_error_fixture(400, body.as_bytes().to_vec(), 0, false).await;
        let error = request
            .send(None, crate::request_budget::max_request_bytes())
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(!error.is_retryable());
        assert_eq!(
            error,
            crate::AiError::Http {
                status: Some(400),
                message: body,
            }
        );
    }

    #[tokio::test]
    async fn http_error_body_preserves_retryable_status_and_bounds_split_utf8() {
        let prefix = "a".repeat(HTTP_ERROR_BODY_LIMIT - 1);
        let body = format!("{prefix}é{}", "omitted".repeat(4096));
        let (request, server) = http_error_fixture(503, body.into_bytes(), 0, false).await;
        let error = request
            .send(None, crate::request_budget::max_request_bytes())
            .await
            .unwrap_err();
        // The client may stop reading before the server finishes writing.
        server.abort();
        let _ = server.await;
        assert!(error.is_retryable());
        assert_eq!(
            error,
            crate::AiError::Http {
                status: Some(503),
                message: format!(
                    "{prefix}�\n[HTTP error body truncated after {HTTP_ERROR_BODY_LIMIT} bytes]"
                ),
            }
        );
    }

    #[tokio::test]
    async fn http_error_body_idle_timeout_keeps_received_text() {
        let (request, server) = http_error_fixture(400, b"partial".to_vec(), 1, true).await;
        let error = request
            .send(
                Some(Duration::from_millis(200)),
                crate::request_budget::max_request_bytes(),
            )
            .await
            .unwrap_err();
        server.abort();
        let _ = server.await;
        assert_eq!(
            error,
            crate::AiError::Http {
                status: Some(400),
                message: "partial\n[HTTP error body idle timeout after 200ms]".into(),
            }
        );
    }

    #[tokio::test]
    async fn incomplete_http_error_body_keeps_received_text() {
        let (request, server) = http_error_fixture(429, b"partial".to_vec(), 1, false).await;
        let error = request
            .send(None, crate::request_budget::max_request_bytes())
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(error.is_retryable());
        let crate::AiError::Http { status, message } = error else {
            panic!("expected HTTP error, got {error}");
        };
        assert_eq!(status, Some(429));
        assert!(
            message.starts_with("partial\n[error reading HTTP error body: "),
            "{message}"
        );
    }

    #[tokio::test]
    async fn model_limit_rejects_wire_expansion_before_transport() {
        let mut model = crate::Model::new("m", "M", crate::Api::OpenaiResponses, "fixture", "");
        model.input_limits = Some(crate::model::ModelInputLimits {
            max_request_bytes: Some(512),
            ..Default::default()
        });
        let mut context = std::borrow::Cow::Owned(crate::Context::default());
        crate::request_budget::preflight(&mut context, model.request_byte_limit()).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = PreparedJsonRequest::new(
            client.post("http://127.0.0.1:1/"),
            &serde_json::json!({"input":context,"extra":"x".repeat(512)}),
        )
        .unwrap();
        let err = request
            .send(None, model.request_byte_limit())
            .await
            .unwrap_err();
        assert!(matches!(err,crate::AiError::Provider{code,..} if code=="request_too_large"));
    }

    #[tokio::test]
    async fn connection_failure_keeps_os_cause_but_not_request_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = PreparedJsonRequest::new(
            client
                .post(format!(
                    "http://user:fixture-sentinel@{address}/private-path?key=fixture-query"
                ))
                .timeout(std::time::Duration::from_secs(2)),
            &(),
        )
        .unwrap();
        let error = request
            .send(None, crate::request_budget::max_request_bytes())
            .await
            .unwrap_err();
        assert!(error.is_retryable());
        let text = error.to_string();
        assert_eq!(
            crate::AiError::http_transport_retryability(&text),
            Some(false)
        );
        assert!(text.contains("connect=true"), "{text}");
        assert!(text.contains("io_kind=ConnectionRefused"), "{text}");
        assert!(text.contains("os_error=Some("), "{text}");
        for sensitive in [
            "fixture-sentinel",
            "fixture-query",
            "private-path",
            &address.to_string(),
        ] {
            assert!(!text.contains(sensitive), "{text}");
        }
    }

    #[tokio::test]
    async fn response_header_timeout_is_classified_without_changing_retryability() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = PreparedJsonRequest::new(
            client
                .post(format!("http://{address}/"))
                .timeout(std::time::Duration::from_millis(100)),
            &(),
        )
        .unwrap();
        let error = request
            .send(None, crate::request_budget::max_request_bytes())
            .await
            .unwrap_err();
        server.abort();
        let _ = server.await;
        assert!(error.is_retryable());
        assert_eq!(
            crate::AiError::http_transport_retryability(&error.to_string()),
            Some(true)
        );
        assert!(error.to_string().contains("timed_out=true"), "{error}");
        assert!(!error.to_string().contains(&address.to_string()), "{error}");
    }

    #[tokio::test]
    async fn server_closing_before_headers_is_retryable_after_formatting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request =
            PreparedJsonRequest::new(client.post(format!("http://{address}/")), &()).unwrap();
        let error = request
            .send(None, crate::request_budget::max_request_bytes())
            .await
            .unwrap_err();
        server.await.unwrap();
        assert_eq!(
            crate::AiError::http_transport_retryability(&error.to_string()),
            Some(true)
        );
    }

    struct Counted<'a>(&'a AtomicUsize);
    impl serde::Serialize for Counted<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            serializer.serialize_str(&"history 🐈\n".repeat(4096))
        }
    }

    #[test]
    fn retry_clones_share_encoded_bytes_and_preserve_custom_headers() {
        let calls = AtomicUsize::new(0);
        let client = reqwest::Client::new();
        let prepared = PreparedJsonRequest::new(
            client
                .post("http://127.0.0.1/request")
                .header("Content-Type", "application/x-rpi-json")
                .header("x-test", "kept")
                .timeout(std::time::Duration::from_secs(7)),
            &Counted(&calls),
        )
        .unwrap();
        for _ in 0..8 {
            let request = prepared.request.try_clone().unwrap();
            let bytes = request.body().unwrap().as_bytes().unwrap();
            assert_eq!(
                bytes.as_ptr(),
                prepared
                    .request
                    .body()
                    .unwrap()
                    .as_bytes()
                    .unwrap()
                    .as_ptr()
            );
            assert_eq!(
                serde_json::from_slice::<String>(bytes).unwrap(),
                "history 🐈\n".repeat(4096)
            );
            assert_eq!(request.headers()["content-type"], "application/x-rpi-json");
            assert_eq!(request.headers()["x-test"], "kept");
            assert_eq!(request.timeout(), Some(&std::time::Duration::from_secs(7)));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn preencoded_body_matches_json_request_headers_and_bytes() {
        let client = reqwest::Client::new();
        let body = r#"{"history":"hello 🐈"}"#.as_bytes().to_vec();
        let encoded = PreparedJsonRequest::new(
            client.post("http://127.0.0.1/request"),
            &serde_json::json!({"history": "hello 🐈"}),
        )
        .unwrap();
        let preencoded = PreparedJsonRequest::new_body(
            client.post("http://127.0.0.1/request"),
            body.clone(),
            true,
        )
        .unwrap();

        let custom = PreparedJsonRequest::new_body(
            client
                .post("http://127.0.0.1/request")
                .header("content-type", "application/x-rpi-json"),
            body.clone(),
            false,
        )
        .unwrap();

        let encoded_request = &encoded.request;
        let preencoded_request = &preencoded.request;
        assert_eq!(
            encoded_request.body().unwrap().as_bytes(),
            preencoded_request.body().unwrap().as_bytes()
        );
        assert_eq!(
            encoded_request.headers().get("content-type"),
            preencoded_request.headers().get("content-type")
        );
        assert_eq!(
            custom.request.headers().get("content-type").unwrap(),
            "application/x-rpi-json"
        );
    }

    #[test]
    fn invalid_url_or_headers_are_rejected_before_sending() {
        let client = reqwest::Client::new();
        assert!(PreparedJsonRequest::new(client.post("not a URL"), &()).is_err());
        assert!(PreparedJsonRequest::new(
            client
                .post("http://127.0.0.1")
                .header("x-test", "invalid\nvalue"),
            &()
        )
        .is_err());
    }
}
