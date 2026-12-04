use reqwest::{RequestBuilder, Response, StatusCode};
use std::{fmt, time::Duration};

#[derive(Debug)]
pub(crate) enum TransferError {
    Request(reqwest::Error),
    Status(StatusCode),
    Body(reqwest::Error),
    SizeLimit,
    Deadline,
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(error) => format_transport_error(f, error),
            Self::Status(status) => write!(f, "HTTP {status}"),
            Self::Body(error) => {
                f.write_str("download failed: ")?;
                format_transport_error(f, error)
            }
            Self::SizeLimit => f.write_str("download exceeds size limit"),
            Self::Deadline => f.write_str("download timed out"),
        }
    }
}

// Preserve the final HTTP response so lookups can distinguish a missing release.
pub(crate) async fn send(request: impl Fn() -> RequestBuilder) -> Result<Response, TransferError> {
    transfer(request, async |response| Ok(response)).await
}

pub(crate) async fn download(
    request: impl Fn() -> RequestBuilder,
    limit: u64,
    budget: Duration,
) -> Result<Vec<u8>, TransferError> {
    let download = transfer(
        || request().timeout(budget),
        async |response| {
            if !response.status().is_success() {
                return Err(TransferError::Status(response.status()));
            }
            read_limited_body(response, limit).await
        },
    );
    tokio::time::timeout(budget, download)
        .await
        .map_err(|_| TransferError::Deadline)?
}

pub(crate) async fn read_limited_body(
    mut response: Response,
    limit: u64,
) -> Result<Vec<u8>, TransferError> {
    if response.content_length().is_some_and(|n| n > limit) {
        return Err(TransferError::SizeLimit);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| TransferError::Body(error.without_url()))?
    {
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err(TransferError::SizeLimit);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn transfer<T>(
    request: impl Fn() -> RequestBuilder,
    receive: impl AsyncFn(Response) -> Result<T, TransferError>,
) -> Result<T, TransferError> {
    let mut backoffs = [Duration::from_millis(250), Duration::from_millis(500)].into_iter();
    loop {
        let backoff = backoffs.next();
        let result = match request().send().await {
            Ok(response) => {
                if let Some(delay) = backoff.and_then(|delay| status_backoff(&response, delay)) {
                    drop(response);
                    tokio::time::sleep(delay).await;
                    continue;
                }
                receive(response).await
            }
            Err(error) => Err(TransferError::Request(error.without_url())),
        };
        let retry = match &result {
            Err(TransferError::Request(error)) => {
                error.is_timeout() || error.is_connect() || error.is_request()
            }
            Err(TransferError::Body(_)) => true,
            _ => false,
        };
        match backoff {
            Some(delay) if retry => tokio::time::sleep(delay).await,
            _ => return result,
        }
    }
}

fn status_backoff(response: &Response, backoff: Duration) -> Option<Duration> {
    if !retryable_status(response.status()) {
        return None;
    }
    let Some(value) = response.headers().get(reqwest::header::RETRY_AFTER) else {
        return Some(backoff);
    };
    let seconds = value.to_str().ok()?.parse().ok()?;
    // A long rate limit needs a later retry by the caller.
    (seconds <= 3).then(|| backoff.max(Duration::from_secs(seconds)))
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

fn format_transport_error(f: &mut fmt::Formatter<'_>, error: &reqwest::Error) -> fmt::Result {
    let kind = if error.is_timeout() {
        "request timed out"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_redirect() {
        "redirect failed"
    } else {
        "request failed"
    };
    // Transfer errors have already had any signed redirect URL removed.
    write!(f, "{kind} ({error})")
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
