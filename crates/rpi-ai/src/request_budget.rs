//! Bound a provider's outgoing view without changing persisted messages or
//! the incremental conversion cache. Native transports also check the wire body.
use crate::{AssistantMessage, Content, Context, Message, StopReason, UserContent};
use std::borrow::Cow;
use std::io::{self, Write};

pub const DEFAULT_MAX_REQUEST_BYTES: usize = 100 * 1024 * 1024;
pub const SIZE_ADVICE: &str = "Provider request exceeds the byte budget. Reduce attachments or tool output, use /compact, or start a new session. Check RPI_MAX_REQUEST_BYTES against the provider's limit.";

pub fn max_request_bytes() -> usize {
    std::env::var("RPI_MAX_REQUEST_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_REQUEST_BYTES)
}

/// Count escaping, fields and delimiters without allocating a second JSON body.
pub fn json_bytes(value: &(impl serde::Serialize + ?Sized)) -> usize {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).map_or(usize::MAX, |_| count.0)
}

/// Check after hooks have projected tools and context. Reserve 10% for the
/// protocol envelope when reducing history, without rejecting a fitting prompt.
pub fn preflight(context: &mut Cow<'_, Context>, limit: usize) -> Result<(), &'static str> {
    let bytes = json_bytes(context.as_ref());
    if bytes <= limit {
        return Ok(());
    }
    reduce(context.to_mut(), bytes, limit - limit / 10);
    if json_bytes(context.as_ref()) > limit {
        return Err(SIZE_ADVICE);
    }
    Ok(())
}

/// An upstream gateway may enforce a smaller limit. Only re-open a request
/// when the projected input can actually shrink. Never discard the latest user
/// input, tool call IDs, tool declarations or signed assistant content.
pub fn smaller_request(context: &Context, target: usize) -> Option<Context> {
    let original = json_bytes(context);
    if original <= target {
        return None;
    }
    let mut smaller = context.clone();
    // On the first 413 strive to halve the body, retaining unrelated text
    // when retiring old images already frees enough space.
    reduce(
        &mut smaller,
        original,
        if target == 0 { original / 2 } else { target },
    );
    (json_bytes(&smaller) < original).then_some(smaller)
}

fn reduce(context: &mut Context, mut bytes: usize, target: usize) {
    let latest = context
        .messages
        .iter()
        .rposition(|m| matches!(m, Message::User(_)));
    for (i, msg) in context.messages.iter_mut().enumerate() {
        if bytes <= target {
            return;
        }
        let blocks = match msg {
            Message::User(user) if Some(i) != latest => match &mut user.content {
                UserContent::Blocks(blocks) => blocks,
                UserContent::Text(_) => continue,
            },
            Message::ToolResult(result) => {
                // Some adapters mirror the image in details. Do not send a
                // second copy when the provider's context is under pressure.
                if let Some(details) = result.details.take() {
                    bytes = bytes.saturating_sub(json_bytes(&details));
                }
                &mut result.content
            }
            _ => continue,
        };
        for block in blocks {
            if bytes <= target {
                return;
            }
            if let Content::Image(_) = block {
                let replacement = Content::text("[Image omitted to fit the request byte limit]");
                let saved = json_bytes(block).saturating_sub(json_bytes(&replacement));
                if saved > 0 {
                    bytes = bytes.saturating_sub(saved);
                    *block = replacement;
                }
            }
        }
    }
    // Keep call/result pairing even for an indivisible, very large tool batch.
    for msg in &mut context.messages {
        if bytes <= target {
            return;
        }
        if let Message::ToolResult(result) = msg {
            let size = json_bytes(&result.content);
            if size > 1024 {
                result.content = vec![Content::text("[Large tool result omitted to fit the request byte limit. Request a smaller excerpt if needed.]")];
                bytes = bytes.saturating_sub(size - json_bytes(&result.content));
            }
        }
    }
    // A prior oversized paste must not block the user's next, smaller turn.
    for (i, msg) in context.messages.iter_mut().enumerate() {
        if bytes <= target {
            return;
        }
        if let Message::User(user) = msg {
            if Some(i) == latest {
                break;
            }
            let size = json_bytes(&user.content);
            if size > 1024 {
                user.content = UserContent::Text(
                    "[Earlier user input omitted to fit the request byte limit]".into(),
                );
                bytes = bytes.saturating_sub(size - json_bytes(&user.content));
            }
        }
    }
}

/// Recognize the leading status, with or without a reason phrase. Both the
/// byte-budget retry and context-overflow fallback see these transport errors.
pub(crate) fn http_413(lower: &str) -> bool {
    fn leading_status(text: &str) -> Option<&str> {
        let code = text.split(|c: char| c == ':' || c.is_whitespace()).next()?;
        (code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit())).then_some(code)
    }
    let status = lower
        .strip_prefix("http error ")
        .or_else(|| lower.strip_prefix("http "))
        .unwrap_or(lower);
    if let Some(code) = leading_status(status) {
        return code == "413";
    }
    // Match the provider's leading error label only. A response body may
    // quote another request's status, even on authentication failures.
    let Some((label, detail)) = lower.split_once(':') else {
        return false;
    };
    if label.contains(['\n', '\r']) {
        return false;
    }
    label.ends_with(" api error (413)")
        || ((label == "request failed" || label.ends_with(" request failed"))
            && detail
                .trim_start()
                .strip_prefix("http ")
                .and_then(leading_status)
                == Some("413"))
}

/// Only a transport rejection before output can be retried. Avoid treating
/// an arbitrary mention of 413 in an extension policy error as an HTTP status.
pub fn size_rejection(message: &AssistantMessage) -> bool {
    if message.stop_reason != StopReason::Error || !message.content.is_empty() {
        return false;
    }
    let Some(error) = message.error_message.as_deref() else {
        return false;
    };
    let lower = error.to_ascii_lowercase();
    if lower.starts_with("extension rejected request:") {
        return false;
    }
    http_413(&lower)
        || lower.starts_with("provider error [request_too_large]:")
        || ((lower.starts_with("http error 400:") || lower.starts_with("http 400:"))
            && [
                "request_too_large",
                "request too large",
                "request body too large",
                "payload too large",
            ]
            .iter()
            .any(|s| lower.contains(s)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImageContent, ToolResultMessage, UserMessage};

    fn image(len: usize) -> Content {
        Content::Image(ImageContent {
            kind: Default::default(),
            data: "A".repeat(len).into(),
            mime_type: "image/png".into(),
        })
    }
    fn user(content: Content) -> Message {
        Message::User(UserMessage::new(UserContent::Blocks(vec![content]), 0))
    }
    fn tool(content: Content) -> Message {
        Message::ToolResult(Box::new(ToolResultMessage {
            role: Default::default(),
            tool_call_id: "call-id".into(),
            tool_name: "read".into(),
            content: vec![content],
            details: Some(serde_json::json!({"image":"B".repeat(2048)})),
            usage: None,
            added_tool_names: vec![],
            is_error: false,
            timestamp: 0,
        }))
    }

    #[test]
    fn fitting_requests_borrow_and_excess_ages_oldest_image_first() {
        let context = Context::new(vec![
            user(image(8192)),
            user(image(2048)),
            user(Content::text("\"🌍\n")),
        ]);
        let mut view = Cow::Borrowed(&context);
        let bytes = serde_json::to_vec(&context).unwrap().len();
        assert_eq!(json_bytes(&context), bytes);
        preflight(&mut view, bytes).unwrap();
        assert!(matches!(view, Cow::Borrowed(_)));
        preflight(&mut view, bytes - 1).unwrap();
        assert_eq!(
            view.messages[0],
            user(Content::text(
                "[Image omitted to fit the request byte limit]"
            ))
        );
        assert!(json_bytes(view.as_ref()) < bytes);
        assert_eq!(&context.messages[1..], &view.messages[1..]);
        assert_eq!(context.messages[0], user(image(8192)));
    }

    #[test]
    fn preserves_current_input_and_tool_pairing_and_drops_duplicate_details() {
        for payload in [image(4096), Content::text("長".repeat(1500))] {
            let ctx = Context::new(vec![user(Content::text("read")), tool(payload)]);
            let mut view = Cow::Borrowed(&ctx);
            preflight(&mut view, 1024).unwrap();
            let Message::ToolResult(r) = &view.messages[1] else {
                panic!()
            };
            assert_eq!(r.tool_call_id, "call-id");
            assert!(r.details.is_none());
            assert!(Content::text_only(&r.content, "").contains("omitted"));
            assert_eq!(ctx.messages[0], view.messages[0]);
        }
        let mut ctx = Context::new(vec![user(image(4096))]);
        assert_eq!(preflight(&mut Cow::Borrowed(&ctx), 512), Err(SIZE_ADVICE));
        assert!(smaller_request(&ctx, 0).is_none());
        ctx.messages.push(user(Content::text("continue")));
        preflight(&mut Cow::Borrowed(&ctx), 512).unwrap();
    }
}
