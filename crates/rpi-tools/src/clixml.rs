//! Windows PowerShell 5.1 CLIXML stream decoding.
//!
//! When stderr is redirected (the capture layer always pipes it), Windows
//! PowerShell 5.1 serializes the error and warning streams as a CLIXML
//! document: a `#< CLIXML` line followed by `<Objs ...>...</Objs>`. The XML is
//! a transport envelope, not the command's text. Forwarding it makes a
//! successful command whose native stderr was redirected look like a failure,
//! hides every failing cmdlet's message behind `_x000D__x000A_` escapes, and
//! leaks the staged script path. pwsh 7 writes plain text and is unaffected.
//!
//! [`ClixmlFilter`] decodes the envelope before the capture layer truncates or
//! spills output, so the preview and the full-output file agree. It never drops
//! an unparsable document: the raw line and its marker pass through unchanged.

use crate::shell_output::{sanitize_and_strip_cr, ChunkFilter};

const MARKER: &str = "#< CLIXML";
/// A serialized record is written as one line. Anything larger is passed
/// through raw rather than buffered without bound.
const MAX_PENDING_BYTES: usize = 1024 * 1024;

/// Decodes CLIXML documents in a captured stream.
#[derive(Default)]
pub(crate) struct ClixmlFilter {
    /// Bytes after the last complete line.
    pending: String,
    /// A `#< CLIXML` marker whose document has not arrived yet. stdout chunks
    /// can be merged between the marker and its document, so the marker is
    /// withheld until the document is seen (or the stream ends).
    marker_pending: bool,
}

impl ChunkFilter for ClixmlFilter {
    fn push(&mut self, chunk: String) -> String {
        self.pending.push_str(&chunk);
        let mut out = String::new();
        if let Some(last_newline) = self.pending.rfind('\n') {
            let complete: String = self.pending.drain(..=last_newline).collect();
            out.push_str(&process_lines(&complete, &mut self.marker_pending));
        }
        if self.pending.len() > MAX_PENDING_BYTES {
            // Fail open: an unterminated line this large is not a record we
            // can decode, and buffering more would grow without bound.
            if self.marker_pending {
                out.push_str(MARKER);
                out.push('\n');
                self.marker_pending = false;
            }
            out.push_str(&self.pending);
            self.pending.clear();
        }
        out
    }

    fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            out.push_str(&process_lines(&pending, &mut self.marker_pending));
        }
        if self.marker_pending {
            out.push_str(MARKER);
            out.push('\n');
            self.marker_pending = false;
        }
        out
    }
}

/// Process complete and trailing lines. A marker is withheld across
/// interleaved stdout lines, so a document can still consume it.
fn process_lines(text: &str, marker_pending: &mut bool) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (line, tail) = match rest.find('\n') {
            Some(index) => rest.split_at(index + 1),
            None => (rest, ""),
        };
        let mut body = line.strip_suffix('\n').unwrap_or(line);
        if let Some(stripped) = body.strip_suffix('\r') {
            body = stripped;
        }
        let trimmed = body.trim_end();
        if let Some(after) = trimmed.strip_prefix(MARKER) {
            if *marker_pending {
                // A second marker before the first document: keep the first.
                out.push_str(MARKER);
                out.push('\n');
            }
            *marker_pending = true;
            let after = after.trim();
            if after.starts_with("<Objs") {
                process_doc_line(after, after, line.ends_with('\n'), marker_pending, &mut out);
            } else if !after.is_empty() {
                // Not a document after all; restore the marker line.
                *marker_pending = false;
                out.push_str(MARKER);
                out.push_str(after);
                out.push('\n');
            }
        } else if body.trim_start().starts_with("<Objs") {
            process_doc_line(body, line, false, marker_pending, &mut out);
        } else {
            out.push_str(line);
        }
        rest = tail;
    }
    out
}

/// Decode one `<Objs ...>...</Objs>` line. `raw` is what to emit when the
/// document is not one we can decode; `had_newline` restores a trailing line
/// ending when `raw` was already stripped of it.
fn process_doc_line(
    doc: &str,
    raw: &str,
    had_newline: bool,
    marker_pending: &mut bool,
    out: &mut String,
) {
    let trimmed = doc.trim();
    let decoded = (trimmed.starts_with("<Objs") && trimmed.ends_with("</Objs>"))
        .then(|| decode_doc(trimmed))
        .flatten();
    match decoded {
        Some(decoded) => {
            *marker_pending = false;
            let text = decoded.trim_end_matches('\n');
            if !text.is_empty() {
                out.push_str(text);
                out.push('\n');
            }
        }
        None => {
            if *marker_pending {
                out.push_str(MARKER);
                out.push('\n');
                *marker_pending = false;
            }
            out.push_str(raw);
            if had_newline && !raw.ends_with('\n') {
                out.push('\n');
            }
        }
    }
}

/// Extract the text streams from one CLIXML document. Returns `None` when the
/// document is malformed or carries no stream this filter can render, which
/// keeps the raw line instead of losing it.
fn decode_doc(doc: &str) -> Option<String> {
    let mut decoded = String::new();
    let mut streams = 0usize;
    let mut rest = doc;
    while let Some(start) = rest.find("<S S=\"") {
        let after = &rest[start + 6..];
        let quote = after.find('"')?;
        let stream = &after[..quote];
        let gt = after[quote + 1..].find('>')?;
        let body_start = quote + 1 + gt + 1;
        let end = after[body_start..].find("</S>")?;
        let text = &after[body_start..body_start + end];
        if is_text_stream(stream) {
            decoded.push_str(&decode_text(text));
            streams += 1;
        }
        rest = &after[body_start + end + 4..];
    }
    if streams > 0 {
        Some(decoded)
    } else if doc.contains("S=\"progress\"") || doc.contains("S='progress'") {
        // Module-loading progress is not command output.
        Some(String::new())
    } else {
        None
    }
}

fn is_text_stream(stream: &str) -> bool {
    ["error", "warning", "verbose", "debug", "information"]
        .iter()
        .any(|name| stream.eq_ignore_ascii_case(name))
}

/// Decode PowerShell's `_xHHHH_` escapes and the XML entities CLIXML uses,
/// then re-apply the capture sanitizer: the decoded text can reintroduce
/// control characters that the raw stream pass had already removed.
fn decode_text(text: &str) -> String {
    let xml = decode_entities(text);
    let decoded = decode_powershell_escapes(&xml);
    sanitize_and_strip_cr(&decoded)
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let semicolon = after
            .char_indices()
            .take(12)
            .find_map(|(index, ch)| (ch == ';').then_some(index));
        let decoded = semicolon.and_then(|end| {
            let entity = &after[1..end];
            match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let code = if let Some(hex) = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok()?
                    } else {
                        entity.strip_prefix('#')?.parse::<u32>().ok()?
                    };
                    char::from_u32(code)
                }
            }
        });
        match (decoded, semicolon) {
            (Some(ch), Some(end)) => {
                out.push(ch);
                rest = &after[end + 1..];
            }
            _ => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_powershell_escapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = index + 7 <= bytes.len()
            && bytes[index] == b'_'
            && (bytes[index + 1] == b'x' || bytes[index + 1] == b'X')
            && bytes[index + 6] == b'_'
            && bytes[index + 2..index + 6]
                .iter()
                .all(u8::is_ascii_hexdigit);
        if escape {
            let hex = std::str::from_utf8(&bytes[index + 2..index + 6]).unwrap_or("");
            if let Some(ch) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
                out.push(ch);
                index += 7;
                continue;
            }
        }
        let ch = text[index..].chars().next().unwrap_or_default();
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filtered(chunks: &[&str]) -> String {
        let mut filter = ClixmlFilter::default();
        let mut out = String::new();
        for chunk in chunks {
            out.push_str(&filter.push((*chunk).to_owned()));
        }
        out.push_str(&filter.finish());
        out
    }

    const ERROR_DOC: &str = r##"#< CLIXML
<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">Get-Item : Cannot find path 'C:\missing' because it does not exist._x000D__x000A_</S><S S="Error">At C:\Temp\rpi-ps-1\script.ps1:1 char:1_x000D__x000A_</S><S S="Error">+ Get-Item C:\missing_x000D__x000A_</S><S S="Error">    + CategoryInfo          : ObjectNotFound: (C:\missing:String) [Get-Item], ItemNotFoundException_x000D__x000A_</S><S S="Error">    + FullyQualifiedErrorId : PathNotFound,Microsoft.PowerShell.Commands.GetItemCommand_x000D__x000A_</S><S S="Error"> _x000D__x000A_</S></Objs>
"##;

    const WARNING_DOC: &str = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">careful</S></Objs>"##;

    const PROGRESS_DOC: &str = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><Obj S="progress" RefId="0"><ToString>Preparing modules for first use.</ToString></Obj></Objs>"##;

    #[test]
    fn error_document_becomes_the_text_it_wraps() {
        let out = filtered(&[ERROR_DOC]);
        for noise in ["#< CLIXML", "<Objs", "</Objs>", "_x000D_", "&gt;", "&amp;"] {
            assert!(!out.contains(noise), "found {noise:?} in {out}");
        }
        assert!(out.contains("Cannot find path 'C:\\missing'"), "{out}");
        assert!(
            out.contains("+ FullyQualifiedErrorId : PathNotFound,Microsoft.PowerShell.Commands.GetItemCommand"),
            "{out}"
        );
        assert!(!out.contains('\r'), "{out}");
        assert!(out.ends_with('\n'), "{out}");
    }

    #[test]
    fn warning_document_keeps_lowercase_stream() {
        assert_eq!(filtered(&[WARNING_DOC]), "careful\n");
        assert_eq!(filtered(&["#< CLIXML\n", WARNING_DOC]), "careful\n");
    }

    #[test]
    fn marker_and_document_may_be_split_by_stdout() {
        // The capture merges stdout and stderr chunks; the marker arrives on
        // stderr, then stdout, then the document.
        let out = filtered(&["#< CLIXML\n", "done\n", &format!("{WARNING_DOC}\n")]);
        assert_eq!(out, "done\ncareful\n");
    }

    #[test]
    fn progress_document_is_dropped() {
        assert_eq!(filtered(&["#< CLIXML\n", &format!("{PROGRESS_DOC}\n")]), "");
    }

    #[test]
    fn malformed_document_passes_through_with_its_marker() {
        let raw = "<Objs Version=\"1.1.0.1\"><S S=\"Error\">truncated\n";
        let out = filtered(&["#< CLIXML\n", raw]);
        assert!(out.contains("#< CLIXML"), "{out}");
        assert!(out.contains(raw), "{out}");
    }

    #[test]
    fn plain_text_is_untouched() {
        let text = "hello\n# not a marker\n<Obj something else>\n";
        assert_eq!(filtered(&[text]), text);
    }

    #[test]
    fn decoding_is_independent_of_chunk_boundaries() {
        let fixture = format!("{ERROR_DOC}tail\n");
        let expected = filtered(&[&fixture]);
        for (index, _) in fixture.char_indices() {
            assert_eq!(
                filtered(&[&fixture[..index], &fixture[index..]]),
                expected,
                "split at {index}"
            );
        }
        let chars: Vec<String> = fixture.chars().map(String::from).collect();
        let pieces: Vec<&str> = chars.iter().map(String::as_str).collect();
        assert_eq!(filtered(&pieces), expected, "one character per chunk");
    }

    #[test]
    fn multiple_documents_are_all_decoded() {
        let out = filtered(&[&format!(
            "#< CLIXML\n{WARNING_DOC}\n#< CLIXML\n{WARNING_DOC}\n"
        )]);
        assert_eq!(out, "careful\ncareful\n");
    }

    #[test]
    fn entity_and_powershell_escapes_are_decoded() {
        let doc = "<Objs><S S=\"Error\">a&lt;b&gt; &amp;c &#65; &#x42; _x0043_ _x000D__x000A_</S></Objs>\n";
        assert_eq!(filtered(&[doc]), "a<b> &c A B C \n");
    }

    #[test]
    fn oversized_unterminated_document_fails_open() {
        let mut filter = ClixmlFilter::default();
        let mut out = filter.push("#< CLIXML\n".to_owned());
        out.push_str(&filter.push(format!("<Objs {}", "x".repeat(MAX_PENDING_BYTES + 1))));
        out.push_str(&filter.finish());
        assert!(out.contains("#< CLIXML"), "marker lost");
        assert!(out.contains("xxxx"), "raw bytes lost");
    }

    #[test]
    fn trailing_marker_and_partial_document_are_flushed() {
        assert_eq!(filtered(&["#< CLIXML"]), "#< CLIXML\n");
        assert_eq!(filtered(&[WARNING_DOC]), "careful\n");
    }

    #[test]
    fn document_without_a_marker_is_still_decoded() {
        assert_eq!(filtered(&[&format!("{WARNING_DOC}\n")]), "careful\n");
    }
}
