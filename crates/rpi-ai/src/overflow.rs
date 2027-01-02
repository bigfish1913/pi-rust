//! Context-window and request-size errors common to compatible transports.
use crate::types::{AssistantMessage, StopReason};
use regex::RegexSet;
use std::sync::OnceLock;

/// Restrict automatic recovery to provider capacity errors. Quota, transient
/// throttling and policy rejections must retain their ordinary disposition.
pub fn explicit_overflow(message: &AssistantMessage) -> bool {
    if message.stop_reason != StopReason::Error {
        return false;
    }
    let Some(text) = message.error_message.as_deref() else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("extension rejected request:")
        || [
            "throttling",
            "service unavailable",
            "rate limit",
            "too many requests",
            "quota",
            "billing",
            "authentication",
            "insufficient balance",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        return false;
    }
    if crate::request_budget::http_413(&lower) {
        return true;
    }
    static ERRORS: OnceLock<RegexSet> = OnceLock::new();
    ERRORS.get_or_init(|| RegexSet::new([
        r"prompt (?:is )?too long|prompt exceeds max length|input is too long for requested model",
        r"\brequest_too_large\b|decoded body exceeds [0-9]+ bytes",
        r"exceeds (?:the )?context window|context[_ ](?:length|window)[_ ]exceeded|context window exceeds limit",
        r"exceeds (?:the )?(?:model'?s )?maximum context length|maximum (?:context|prompt) length is [0-9,]+",
        r"input token count.*exceeds the maximum|reduce the length of the messages",
        r"exceeds (?:the )?maximum allowed input length|input .*longer than the model'?s context length",
        r"exceeds the available context size|greater than the context length|exceeded model token limit",
        r"too large for model with [0-9]+ maximum context length|prompt has [0-9,]+ tokens?, but the configured context size",
        r"range of input length should be|too many tokens|token limit exceeded|prompt token count .*exceeds the limit",
    ]).expect("static overflow patterns")).is_match(&lower)
}

/// Include silent overflows and responses truncated below the requested limit.
pub fn needs_compaction(message: &AssistantMessage, model: &crate::Model) -> bool {
    if message.model != model.id || message.provider != model.provider {
        return false;
    }
    let input = message
        .usage
        .input
        .saturating_add(message.usage.cache_read)
        .max(0) as u64;
    match message.stop_reason {
        StopReason::Error => explicit_overflow(message),
        StopReason::Stop => model.context_window > 0 && input > model.context_window,
        StopReason::Length => {
            (model.max_tokens > 0
                && message.usage.output >= 0
                && (message.usage.output as u64) < model.max_tokens)
                || (message.usage.output == 0
                    && model.context_window > 0
                    && u128::from(input) * 100 >= u128::from(model.context_window) * 99)
        }
        _ => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_errors_exclude_limits_and_policy_messages() {
        let mut m = AssistantMessage::empty(crate::Api::Faux, "fixture", "model", 0);
        m.stop_reason = StopReason::Error;
        for text in [
            "prompt is too long: 44 tokens",
            "context_length_exceeded",
            "413 status code (no body)",
            "HTTP 413 Payload Too Large",
            "http error 413: gateway rejection",
            "413",
            "This model's maximum context length is 1000 tokens",
            "provider API error (413): oversized",
            "Acme request failed: HTTP 413: oversized",
            "tool: request_too_large",
            "input token count (500) exceeds the maximum number of tokens allowed",
        ] {
            m.error_message = Some(text.into());
            assert!(explicit_overflow(&m), "{text}");
        }
        for text in [
            "Throttling error: Too many tokens",
            "Extension rejected request: context_length_exceeded",
            "rate limit: token limit exceeded",
            "my_request_too_large_v2",
            "response included 413 status",
            "HTTP 4130: unrelated",
            "http error 401: upstream API error (413): quoted example",
            "http error 429: nested request failed: HTTP 413 too large",
            "429 too many requests",
            "service unavailable: too many tokens",
        ] {
            m.error_message = Some(text.into());
            assert!(!explicit_overflow(&m), "{text}");
        }
        let mut model = crate::Model::new("model", "Model", crate::Api::Faux, "fixture", "");
        model.context_window = 1000;
        m.stop_reason = StopReason::Stop;
        m.usage.input = 970;
        m.usage.cache_read = 31;
        assert!(needs_compaction(&m, &model));
        m.stop_reason = StopReason::Length;
        model.max_tokens = 200;
        m.usage.output = 200;
        assert!(!needs_compaction(&m, &model));
        m.usage.output = 100;
        assert!(needs_compaction(&m, &model));
        m.model = "other".into();
        assert!(!needs_compaction(&m, &model));
    }
}
