//! Mirrors `packages/ai/src/utils/json-parse.ts` — JSON repair + streaming
//! partial-JSON parsing used by the Anthropic SSE mapper to recover tool-call
//! arguments that arrive as malformed / incomplete JSON deltas.
//!
//! TS uses `partial-json`'s `parse` for the streaming arm. The Rust port
//! implements a small incremental parser that accepts truncated-but-otherwise-
//! valid JSON by closing any open objects/arrays/strings at the cursor. This
//! yields an empty object when the input cannot be recovered. Final tool-call
//! parsing instead checks the original buffer for a complete JSON value.
//!
//! `repair_json` is a faithful port of the TS control-character / invalid-
//! escape repair pass.

/// The set of valid JSON string escapes — mirrors TS `VALID_JSON_ESCAPES`.
const VALID_JSON_ESCAPES: &[char] = &['"', '\\', '/', 'b', 'f', 'n', 'r', 't', 'u'];

fn is_control_character(c: char) -> bool {
    (c as u32) <= 0x1f
}

fn escape_control_character(c: char) -> String {
    match c {
        '\u{0008}' => "\\b".to_string(),
        '\u{000c}' => "\\f".to_string(),
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        _ => format!("\\u{:04x}", c as u32),
    }
}

/// Repair malformed JSON string literals by escaping raw control characters
/// and doubling backslashes before invalid escape characters. Mirrors TS
/// `repairJson`.
pub fn repair_json(json: &str) -> String {
    let chars: Vec<char> = json.chars().collect();
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if !in_string {
            repaired.push(c);
            if c == '"' {
                in_string = true;
            }
            i += 1;
            continue;
        }

        // Inside a string.
        if c == '"' {
            repaired.push(c);
            in_string = false;
            i += 1;
            continue;
        }

        if c == '\\' {
            let next = chars.get(i + 1).copied();
            match next {
                None => {
                    // Trailing backslash → double it.
                    repaired.push('\\');
                    repaired.push('\\');
                    i += 1;
                    continue;
                }
                Some('u') => {
                    let unicode_digits: String = chars[i + 2..].iter().take(4).collect();
                    if unicode_digits.len() == 4
                        && unicode_digits.chars().all(|d| d.is_ascii_hexdigit())
                    {
                        repaired.push('\\');
                        repaired.push('u');
                        repaired.push_str(&unicode_digits);
                        i += 6; // \, u, 4 digits
                        continue;
                    }
                    // Invalid \u → double backslash.
                    repaired.push('\\');
                    repaired.push('\\');
                    i += 1;
                    continue;
                }
                Some(n) if VALID_JSON_ESCAPES.contains(&n) => {
                    repaired.push('\\');
                    repaired.push(n);
                    i += 2;
                    continue;
                }
                Some(_) => {
                    // Invalid escape → double the backslash.
                    repaired.push('\\');
                    repaired.push('\\');
                    i += 1;
                    continue;
                }
            }
        }

        if is_control_character(c) {
            repaired.push_str(&escape_control_character(c));
        } else {
            repaired.push(c);
        }
        i += 1;
    }

    repaired
}

/// Parse JSON, repairing malformed string literals on failure. Mirrors TS
/// `parseJsonWithRepair<T>`.
pub fn parse_json_with_repair(json: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str(json).or_else(|_| {
        let repaired = repair_json(json);
        if repaired == json {
            // No repair applied → propagate original error.
            serde_json::from_str(json)
        } else {
            serde_json::from_str(&repaired)
        }
    })
}

/// Parse potentially incomplete JSON with the original close-and-parse policy.
pub fn parse_streaming_json(json: Option<&str>) -> serde_json::Value {
    parse_partial_json(json, false)
}

/// Parse a preview, dropping an unfinished tail member when closing the JSON.
/// Final tool arguments must be parsed from the original buffer.
pub fn parse_streaming_json_preview(json: Option<&str>) -> serde_json::Value {
    parse_partial_json(json, true)
}

/// Parse a completed tool argument buffer. Some providers omit the buffer for
/// parameterless calls. Preserve string-escape repair, but require a complete
/// JSON value for any supplied bytes.
#[cfg(feature = "providers")]
pub(crate) fn parse_final_tool_arguments(
    json: &str,
) -> Result<serde_json::Value, serde_json::Error> {
    if json.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    parse_json_with_repair(json)
}

// A preview may end anywhere in an escape, including between surrogate halves.
// Leave that suffix pending so repair_json doesn't turn it into literal text.
fn preview_prefix(mut text: &str) -> &str {
    fn trailing_escape(text: &str) -> Option<(&str, &str)> {
        let (index, _) = text
            .char_indices()
            .rev()
            .take(6)
            .find(|&(_, ch)| ch == '\\')?;
        let (before, tail) = (&text[..index], &text[index + 1..]);
        let slashes = before.bytes().rev().take_while(|&b| b == b'\\').count();
        (slashes % 2 == 0).then_some((before, tail))
    }
    if let Some((before, tail)) = trailing_escape(text) {
        if tail.is_empty()
            || tail.strip_prefix('u').is_some_and(|digits| {
                digits.len() < 4 && digits.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            text = before;
        }
    }
    if let Some((before, tail)) = trailing_escape(text) {
        if let Some(digits) = tail.strip_prefix('u') {
            if digits.len() == 4 && matches!(u16::from_str_radix(digits, 16), Ok(0xd800..=0xdbff)) {
                return before;
            }
        }
    }
    text
}

fn parse_partial_json(json: Option<&str>, recover_prefix: bool) -> serde_json::Value {
    if let Some(json) = json.map(str::trim).filter(|json| !json.is_empty()) {
        if let Ok(value) = serde_json::from_str(json) {
            return value;
        }
        let json = if recover_prefix {
            preview_prefix(json)
        } else {
            json
        };
        let repaired = repair_json(json);
        if repaired != json {
            if let Ok(value) = serde_json::from_str(&repaired) {
                return value;
            }
        }
        if let Ok(value) = serde_json::from_str(&close_truncated_json(json, recover_prefix)) {
            return value;
        }
        if repaired != json {
            if let Ok(value) =
                serde_json::from_str(&close_truncated_json(&repaired, recover_prefix))
            {
                return value;
            }
        }
    }
    serde_json::Value::Object(serde_json::Map::new())
}

/// Close any open string/object/array in a truncated JSON document.
fn close_truncated_json(s: &str, recover_prefix: bool) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(chars.len() + 8);
    let mut stack: Vec<char> = Vec::new(); // '{' or '['
    let mut in_string = false;
    let mut escape = false;
    let mut last_nonspace = None;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        out.push(c);
        if in_string {
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
                last_nonspace = Some('"');
            }
            i += 1;
            continue;
        }
        if !c.is_whitespace() {
            last_nonspace = Some(c);
        }
        match c {
            '"' => in_string = true,
            '{' | '[' => stack.push(c),
            '}' | ']' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }

    // If inside a string, terminate it.
    if in_string {
        out.push('"');
    }

    // A cut inside a member (`"key":`, a truncated literal, a bare key, a
    // trailing comma) makes the closed document invalid and used to throw away
    // the whole parsed prefix. Drop only the incomplete tail so the complete
    // members already received survive.
    if recover_prefix {
        drop_incomplete_tail(&mut out, stack.last() == Some(&'{'));
    } else if last_nonspace == Some(',') {
        if let Some(pos) = out.rfind(',') {
            out.remove(pos);
        }
    }

    // Close open containers in reverse order.
    while let Some(top) = stack.pop() {
        out.push(match top {
            '{' => '}',
            '[' => ']',
            other => other,
        });
    }
    out
}

/// Characters that can make up a bare JSON literal or number token.
fn is_bare_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// Byte index of the quote that opens the string ending at the final byte of
/// `s` (an unescaped closing quote). `None` when the string never opened.
fn opening_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = bytes.len().checked_sub(1)?;
    while i > 0 {
        i -= 1;
        if bytes[i] != b'"' {
            continue;
        }
        let mut backslashes = 0;
        let mut j = i;
        while j > 0 && bytes[j - 1] == b'\\' {
            backslashes += 1;
            j -= 1;
        }
        if backslashes % 2 == 0 {
            return Some(i);
        }
    }
    None
}

/// Whether `token` is a complete bare JSON value, so it may be kept as-is.
fn is_complete_token(token: &str) -> bool {
    match token {
        "true" | "false" | "null" => true,
        _ => serde_json::from_str::<serde_json::Value>(token).is_ok_and(|value| value.is_number()),
    }
}

/// Remove one incomplete tail member from `out`, repeating until the tail is a
/// closable boundary. `in_object` is whether the innermost open container is an
/// object, which is what makes a trailing string a key rather than a value.
fn drop_incomplete_tail(out: &mut String, in_object: bool) {
    loop {
        let end = out.trim_end().len();
        let trimmed = &out[..end];
        let Some(last) = trimmed.chars().next_back() else {
            out.truncate(0);
            return;
        };
        match last {
            // `...,` — closing the container after a comma is invalid.
            ',' => out.truncate(end - 1),
            // `"key":` — the member has no value yet.
            ':' => {
                let before = trimmed[..end - 1].trim_end();
                match before.chars().next_back() {
                    Some('"') => match opening_quote(before) {
                        Some(start) => out.truncate(start),
                        None => out.truncate(before.len()),
                    },
                    _ => out.truncate(before.len()),
                }
            }
            // A closed string is either a value (keep) or a key missing its
            // value (drop) — only inside an object.
            '"' => {
                let Some(start) = opening_quote(trimmed) else {
                    out.truncate(end - 1);
                    continue;
                };
                let before = trimmed[..start].trim_end();
                if in_object && matches!(before.chars().next_back(), Some('{') | Some(',')) {
                    out.truncate(start);
                } else {
                    return;
                }
            }
            c if is_bare_token_char(c) => {
                let start = trimmed
                    .char_indices()
                    .rev()
                    .find(|(_, c)| !is_bare_token_char(*c))
                    .map_or(0, |(i, c)| i + c.len_utf8());
                if is_complete_token(&trimmed[start..]) {
                    return;
                }
                out.truncate(start);
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preview_only_shows_complete_unicode_escapes() {
        let prefix = r#"{"path":"a","text":"ok"#;
        let emoji = r"\uD83C\uDF0D";
        for cut in 1..emoji.len() {
            let partial = format!("{prefix}{}", &emoji[..cut]);
            assert_eq!(
                parse_streaming_json_preview(Some(&partial)),
                json!({"path":"a", "text":"ok"}),
                "cut {cut}"
            );
        }
        assert_eq!(
            parse_streaming_json_preview(Some(&format!("{prefix}{emoji}"))),
            json!({"path":"a", "text":"ok🌍"})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"text":"\\u12"#)),
            json!({"text":r"\u12"})
        );
    }

    #[test]
    fn parse_streaming_json_complete() {
        let v = parse_streaming_json(Some(r#"{"path":"a","text":"b"}"#));
        assert_eq!(v, json!({"path":"a","text":"b"}));
    }

    #[test]
    fn parse_streaming_json_truncated_object() {
        // Missing closing brace + value.
        let v = parse_streaming_json(Some(r#"{"path":"A"#));
        // Best-effort: should at least produce an object (possibly with path).
        assert!(v.is_object());
    }

    #[test]
    fn parse_streaming_json_repair_invalid_escape() {
        // The TS test uses `{"path":"A\H","text":"col1\tcol2"}` — `\H` is an
        // invalid escape that `repair_json` doubles to `\\H`, and `\t` is a
        // valid escape left intact. After repair serde should parse it.
        let raw = r#"{"path":"A\H","text":"col1\tcol2"}"#;
        let repaired = repair_json(raw);
        assert!(repaired.contains(r#"path":"A\\H"#));
        let v: serde_json::Value = serde_json::from_str(&repaired).expect("repaired parses");
        assert_eq!(v["path"], json!("A\\H"));
        assert_eq!(v["text"], json!("col1\tcol2"));
    }

    #[test]
    fn parse_streaming_json_empty() {
        assert_eq!(parse_streaming_json(None), json!({}));
        assert_eq!(parse_streaming_json(Some("")), json!({}));
        assert_eq!(parse_streaming_json(Some("   ")), json!({}));
    }

    #[test]
    fn parse_streaming_json_garbage_is_object() {
        // Total parse failure must still yield an object, never panic.
        let v = parse_streaming_json(Some("not json at all"));
        assert!(v.is_object());
    }

    #[test]
    fn repair_trailing_backslash() {
        let repaired = repair_json(r#"{"a":"b\"#);
        // Trailing backslash doubled.
        assert!(repaired.ends_with(r#"b\\"#) || repaired.ends_with(r#""b\\""#));
    }

    #[test]
    fn close_truncated_array() {
        let closed = close_truncated_json(r#"[1,2,3"#, false);
        assert_eq!(closed, "[1,2,3]");
    }

    #[test]
    fn close_truncated_nested_with_trailing_comma() {
        let closed = close_truncated_json(r#"{"a":{"b":1,"#, false);
        assert_eq!(closed, r#"{"a":{"b":1}}"#);
    }

    /// A stream that stops right after `"key":` must keep the members that
    /// already arrived. Anthropic `input_json_delta` frames split at token
    /// boundaries, so this cut point is routine; it used to collapse the
    /// rendered arguments to `{}`.
    #[test]
    fn streaming_json_keeps_prefix_when_cut_after_colon() {
        let partial = r#"{"path":"/x","limit":"#;
        assert_eq!(parse_streaming_json(Some(partial)), json!({}));
        assert_eq!(
            parse_streaming_json_preview(Some(partial)),
            json!({"path": "/x"})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"a":1,"b"#)),
            json!({"a": 1})
        );
    }

    /// A cut inside a literal (`tru`, `-`) drops only that literal, not the
    /// object prefix.
    #[test]
    fn streaming_json_keeps_prefix_when_cut_mid_literal() {
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"path":"/x","recursive":tru"#)),
            json!({"path": "/x"})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"path":"/x","limit":-"#)),
            json!({"path": "/x"})
        );
    }

    /// A complete trailing number/literal is a value, not a partial token.
    #[test]
    fn streaming_json_keeps_complete_trailing_values() {
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"limit":12"#)),
            json!({"limit": 12})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"a":1.5,"b":true"#)),
            json!({"a": 1.5, "b": true})
        );
        // Arrays keep a complete value but drop a truncated one.
        assert_eq!(parse_streaming_json_preview(Some(r#"[1,2"#)), json!([1, 2]));
        assert_eq!(parse_streaming_json_preview(Some(r#"[1,tru"#)), json!([1]));
    }

    /// Dropping a trailing comma must look at the tail only: a comma inside a
    /// string value is data, not a separator.
    #[test]
    fn streaming_json_keeps_comma_inside_a_string() {
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"text":"a,b","#)),
            json!({"text": "a,b"})
        );
    }

    /// A truncated key (closed string with nothing after it) is dropped, and a
    /// complete string value is kept.
    #[test]
    fn streaming_json_distinguishes_key_from_value() {
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"a":1,"parti"#)),
            json!({"a": 1})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"{"a":"value"#)),
            json!({"a": "value"})
        );
        assert_eq!(
            parse_streaming_json_preview(Some(r#"["a","b""#)),
            json!(["a", "b"])
        );
    }
}
