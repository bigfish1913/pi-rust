use reqwest::{RequestBuilder, Response, StatusCode};
use std::time::Duration;

// These requests are read-only. Preserve the final HTTP response so callers
// can distinguish a missing release from a failed lookup.
pub(crate) async fn send(request: impl Fn() -> RequestBuilder) -> Result<Response, reqwest::Error> {
    for backoff in [Duration::from_millis(250), Duration::from_millis(500)] {
        let result = request().send().await;
        let delay = match &result {
            Err(error) if error.is_timeout() || error.is_connect() || error.is_request() => backoff,
            Ok(response) if retryable_status(response.status()) => {
                if let Some(value) = response.headers().get(reqwest::header::RETRY_AFTER) {
                    let Some(seconds) = value.to_str().ok().and_then(|value| value.parse().ok())
                    else {
                        return result;
                    };
                    // A long rate limit needs a later retry by the caller.
                    if seconds > 3 {
                        return result;
                    }
                    backoff.max(Duration::from_secs(seconds))
                } else {
                    backoff
                }
            }
            _ => return result,
        };
        drop(result);
        tokio::time::sleep(delay).await;
    }
    request().send().await
}

fn retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

pub(crate) fn transport_error(error: reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "request timed out"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_redirect() {
        "redirect failed"
    } else {
        "request failed"
    };
    // Errors after a redirect may contain a signed release-asset URL.
    format!("{kind} ({})", error.without_url())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn retries_transient_requests_and_preserves_terminal_statuses() {
        let responses = [
            None, // A peer that closes before sending headers.
            Some("503 Service Unavailable\r\nRetry-After: 0"),
            Some("200 OK"),
            Some("404 Not Found"),
            Some("403 Forbidden"),
            Some("429 Too Many Requests\r\nRetry-After: 60"),
        ];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for response in responses {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                if let Some(status) = response {
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        for expected in [200, 404, 403, 429] {
            let response = send(|| client.get(&url)).await.unwrap();
            assert_eq!(response.status(), expected);
        }
        server.await.unwrap();
    }
}
