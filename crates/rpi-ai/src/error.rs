//! Mirrors the error surfaces implied by `packages/ai/src` — no single TS file;
//! the variants collect every failure mode the ai crate can surface to a caller.
//!
//! Providers convert their wire-level failures into `AiError` before encoding
//! them as an `AssistantMessageEvent::Error` (so the stream never panics). The
//! agent loop and harness see `AiError` only when they themselves drive a
//! provider call directly (e.g. compaction's standalone stream).

use std::fmt;

const HTTP_STATUS_ERROR_PREFIX: &str = "http error ";
const SSE_ERROR_PREFIX: &str = "sse error: ";
const SSE_BODY_INTERRUPTED: &str = "interrupted sse body: ";
const SSE_BODY_READ_FAILED: &str = "error reading sse body: ";

/// Every failure mode the `pi-ai` crate can surface.
#[derive(Debug, Clone, PartialEq)]
pub enum AiError {
    /// HTTP transport failure (connection, DNS, TLS, non-retryable status).
    Http {
        status: Option<u16>,
        message: String,
    },
    /// SSE body read, parse, or stream-corruption failure.
    Sse { message: String },
    /// Auth failure (401/403, missing/expired key).
    Auth { message: String },
    /// Operation cancelled via `CancellationToken`.
    Abort { message: String },
    /// JSON-Schema validation of tool arguments failed (after coercion).
    Schema { message: String },
    /// Provider returned a structured error body.
    Provider { code: String, message: String },
    /// Usage / cost computation failed (malformed provider usage payload).
    Usage { message: String },
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AiError::Http {
                status: Some(s),
                message,
            } => {
                write!(f, "{HTTP_STATUS_ERROR_PREFIX}{s}: {message}")
            }
            AiError::Http {
                status: None,
                message,
            } => write!(f, "http error: {message}"),
            AiError::Sse { message } => write!(f, "{SSE_ERROR_PREFIX}{message}"),
            AiError::Auth { message } => write!(f, "auth error: {message}"),
            AiError::Abort { message } => write!(f, "abort error: {message}"),
            AiError::Schema { message } => write!(f, "schema error: {message}"),
            AiError::Provider { code, message } => write!(f, "provider error [{code}]: {message}"),
            AiError::Usage { message } => write!(f, "usage error: {message}"),
        }
    }
}

impl std::error::Error for AiError {}

impl AiError {
    /// Recover retryability from an HTTP status rendered into an assistant error.
    pub fn http_status_retryability(message: &str) -> Option<bool> {
        let (status, _) = message
            .strip_prefix(HTTP_STATUS_ERROR_PREFIX)?
            .split_once(": ")?;
        status.parse().ok().map(Self::is_retryable_http_status)
    }

    fn is_retryable_http_status(status: u16) -> bool {
        matches!(status, 408 | 409 | 429) || status >= 500
    }

    #[cfg(feature = "providers")]
    pub(crate) fn sse_body_read_error(detail: String, interrupted: bool) -> Self {
        let prefix = if interrupted {
            SSE_BODY_INTERRUPTED
        } else {
            SSE_BODY_READ_FAILED
        };
        Self::Sse {
            message: format!("{prefix}{detail}"),
        }
    }

    /// Recover the typed SSE body read decision after the provider has rendered
    /// the error as an assistant message. Other errors have no such decision.
    pub fn sse_body_retryability(message: &str) -> Option<bool> {
        let detail = message.strip_prefix(SSE_ERROR_PREFIX)?;
        if detail.starts_with(SSE_BODY_INTERRUPTED) {
            Some(true)
        } else if detail.starts_with(SSE_BODY_READ_FAILED) {
            Some(false)
        } else {
            None
        }
    }

    /// True if this error originated from cancellation (not a provider fault).
    pub fn is_abort(&self) -> bool {
        matches!(self, AiError::Abort { .. })
    }

    /// True if retryable under `retry_provider_request` — matches the TS retry
    /// predicate (408/409/429/>=500 plus transport-level Http with no status).
    pub fn is_retryable(&self) -> bool {
        match self {
            AiError::Http {
                status: Some(s), ..
            } => Self::is_retryable_http_status(*s),
            AiError::Http { status: None, .. } => true,
            _ => false,
        }
    }
}
