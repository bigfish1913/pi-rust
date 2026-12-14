//! PowerShell CLIXML stream decoding.
//!
//! Both Windows PowerShell 5.1 and pwsh 7 serialize the error, warning,
//! verbose, debug and information streams as a CLIXML document whenever stderr
//! is redirected, and the capture layer always pipes it: a `#< CLIXML` line
//! followed by `<Objs ...>...</Objs>`. The XML is a transport envelope, not the
//! command's text. Forwarding it makes a successful command whose native stderr
//! was redirected look like a failure, hides every failing cmdlet's message
//! behind `_x000D__x000A_` escapes, and leaks the staged script path through an
//! information record's `Source` element. pwsh 7 also embeds its VT sequences
//! as `_x001B_` escapes, so the decoded text still needs the ANSI pass.
//!
//! [`ClixmlFilter`] decodes the envelope before the capture layer truncates or
//! spills output, so the preview and the full-output file agree. It never drops
//! text it cannot render: an unparsable document, an unknown stream, and a
//! document no marker announced all pass through untouched.

use crate::shell_output::{sanitize_and_strip_cr, ChunkFilter};

const MARKER: &str = "#< CLIXML";
/// Every document the serializers emit carries this namespace. Requiring it
/// keeps a command that prints its own `<Objs ...>` sample out of the decoder.
const NAMESPACE: &str = "http://schemas.microsoft.com/powershell/2004/04";
/// A serialized record is written as one line. Anything larger is passed
/// through raw rather than buffered without bound.
const MAX_PENDING_BYTES: usize = 1024 * 1024;

/// What one envelope turned out to carry.
enum Decoded {
    /// Text the caller must see.
    Text(String),
    /// Records that are not command output: module-loading progress and
    /// information records.
    NotOutput,
}

/// Decodes CLIXML documents in a captured stream.
#[derive(Default)]
pub(crate) struct ClixmlFilter {
    /// Bytes after the last complete line.
    pending: String,
    /// A `#< CLIXML` marker whose document has not arrived yet. stdout chunks
    /// can be merged between the marker and its document, so the marker is
    /// withheld until the document is seen (or the stream ends). It also
    /// separates a real envelope from a document the command printed itself.
    marker_pending: bool,
}

impl ChunkFilter for ClixmlFilter {
    fn push(&mut self, chunk: String) -> String {
        // Nothing buffered and the chunk ends on a line boundary: decode it
        // without copying it into `pending` first.
        if self.pending.is_empty() && chunk.ends_with('\n') {
            return process_lines(&chunk, &mut self.marker_pending);
        }
        self.pending.push_str(&chunk);
        let mut out = String::new();
        if let Some(last_newline) = self.pending.rfind('\n') {
            let tail = self.pending.split_off(last_newline + 1);
            let complete = std::mem::replace(&mut self.pending, tail);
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
                // Not a document after all; restore the line as it arrived.
                *marker_pending = false;
                out.push_str(body);
                if line.ends_with('\n') {
                    out.push('\n');
                }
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
    let decoded = (trimmed.starts_with("<Objs") && trimmed.contains(NAMESPACE))
        .then(|| decode_doc(trimmed))
        .flatten();
    match decoded {
        Some(Decoded::Text(text)) => {
            *marker_pending = false;
            let text = text.trim_end_matches('\n');
            if !text.is_empty() {
                out.push_str(text);
                out.push('\n');
            }
        }
        // Noise is dropped only for an envelope a marker announced; a document
        // the command printed itself is the caller's own text.
        Some(Decoded::NotOutput) if *marker_pending => {
            *marker_pending = false;
        }
        Some(Decoded::NotOutput) | None => {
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
/// document is malformed or carries a stream this filter cannot render, which
/// keeps the raw line instead of losing it.
fn decode_doc(doc: &str) -> Option<Decoded> {
    let mut decoded = String::new();
    let mut text_streams = 0usize;
    let mut rest = doc;
    while let Some(start) = rest.find("<S S=\"") {
        let after = &rest[start + 6..];
        let (stream, body_start) = split_record_head(after)?;
        let end = after[body_start..].find("</S>")?;
        if is_text_stream(stream) {
            let text = decode_text(&after[body_start..body_start + end]);
            if !text.is_empty() {
                if !decoded.is_empty() && !decoded.ends_with('\n') {
                    // A record without a line ending of its own would run into
                    // the next one; pwsh 7's warning record carries none.
                    decoded.push('\n');
                }
                decoded.push_str(&text);
            }
            text_streams += 1;
        } else if !is_ignorable_stream(stream) {
            return None;
        }
        rest = &after[body_start + end + 4..];
    }
    if text_streams > 0 {
        return Some(Decoded::Text(decoded));
    }
    // Without a string record the document can only be progress/information
    // noise, and only when every object record is one of those.
    ignorable_object_records(doc).then_some(Decoded::NotOutput)
}

/// Split `<Name S="stream" ...>` at the attribute: the stream name and the
/// index where the record body starts.
fn split_record_head(after: &str) -> Option<(&str, usize)> {
    let quote = after.find('"')?;
    let stream = &after[..quote];
    let gt = after[quote + 1..].find('>')?;
    Some((stream, quote + 1 + gt + 1))
}

/// True when the document carries at least one `<Obj S="...">` record and every
/// such record is progress or information.
fn ignorable_object_records(doc: &str) -> bool {
    let mut seen = false;
    let mut rest = doc;
    while let Some(start) = rest.find("<Obj S=\"") {
        let after = &rest[start + 8..];
        let Some(quote) = after.find('"') else {
            return false;
        };
        if !is_ignorable_stream(&after[..quote]) {
            return false;
        }
        seen = true;
        rest = &after[quote..];
    }
    seen
}

/// Streams that carry text the caller should see.
fn is_text_stream(stream: &str) -> bool {
    ["error", "warning", "verbose", "debug"]
        .iter()
        .any(|name| stream.eq_ignore_ascii_case(name))
}

/// Streams that never carry command output. `information` belongs here even
/// though it wraps `Write-Host` text: the host already wrote that text to
/// stdout, so decoding the record as well would duplicate it.
fn is_ignorable_stream(stream: &str) -> bool {
    ["progress", "information"]
        .iter()
        .any(|name| stream.eq_ignore_ascii_case(name))
}

/// Decode PowerShell's `_xHHHH_` escapes and the XML entities CLIXML uses,
/// then re-apply the capture sanitizer: the decoded text can reintroduce
/// control characters (and, for pwsh 7, ANSI sequences) that the raw stream
/// pass had already removed.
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
        if let Some((unit, next)) = escape_unit(bytes, index) {
            if let Some(ch) = char::from_u32(u32::from(unit)) {
                out.push(ch);
                index = next;
                continue;
            }
            // A character outside the BMP is written as a surrogate pair: two
            // escapes that need each other to become one character.
            if let Some((low, after_pair)) = escape_unit(bytes, next) {
                let mut pair = char::decode_utf16([unit, low]);
                if let (Some(Ok(ch)), None) = (pair.next(), pair.next()) {
                    out.push(ch);
                    index = after_pair;
                    continue;
                }
            }
        }
        let ch = text[index..].chars().next().unwrap_or_default();
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Read one `_xHHHH_` escape at `index`: its UTF-16 code unit and the index
/// just past the escape.
fn escape_unit(bytes: &[u8], index: usize) -> Option<(u16, usize)> {
    if index + 7 > bytes.len()
        || bytes[index] != b'_'
        || (bytes[index + 1] != b'x' && bytes[index + 1] != b'X')
        || bytes[index + 6] != b'_'
    {
        return None;
    }
    let hex = std::str::from_utf8(&bytes[index + 2..index + 6]).ok()?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((u16::from_str_radix(hex, 16).ok()?, index + 7))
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
        let doc = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">a&lt;b&gt; &amp;c &#65; &#x42; _x0043_ _x000D__x000A_</S></Objs>
"##;
        assert_eq!(filtered(&[doc]), "a<b> &c A B C \n");
    }

    /// A real information record. `Write-Host` wrote `hi-host` to stdout
    /// already, so the envelope only adds noise and the staged script path.
    const INFORMATION_DOC: &str = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><Obj S="information" RefId="0"><TN RefId="0"><T>System.Management.Automation.InformationRecord</T><T>System.Object</T></TN><ToString>hi-host</ToString><Props><S N="Message">hi-host</S><S N="Source">C:\Temp\rpi-ps-1\script.ps1</S><Obj N="Tags" RefId="2"><LST><S>PSHOST</S></LST></Obj></Props></Obj></Objs>"##;

    #[test]
    fn information_record_is_dropped_with_its_marker() {
        assert_eq!(
            filtered(&["#< CLIXML\n", &format!("{INFORMATION_DOC}\n")]),
            ""
        );
        let out = filtered(&["hi-host\n#< CLIXML\n", &format!("{INFORMATION_DOC}\n")]);
        assert_eq!(out, "hi-host\n", "the stdout text must survive: {out}");
    }

    #[test]
    fn information_record_without_a_marker_keeps_the_raw_line() {
        let doc = format!("{INFORMATION_DOC}\n");
        assert_eq!(filtered(&[&doc]), doc);
    }

    #[test]
    fn a_document_the_command_printed_is_not_decoded() {
        // Samples a command prints itself carry no PowerShell namespace, and a
        // real-looking one is untouched unless a marker announced it.
        let sample = "<Objs Version=\"1.1.0.1\"><S S=\"Error\">boom_x000D__x000A_</S></Objs>\n";
        assert_eq!(filtered(&[sample]), sample);
        let progress = "<Objs Version=\"1.1.0.1\"><Obj S=\"progress\" RefId=\"0\" /></Objs>\n";
        assert_eq!(filtered(&[progress]), progress);
        let namespaced = format!("{PROGRESS_DOC}\n");
        assert_eq!(filtered(&[&namespaced]), namespaced, "silently dropped");
    }

    #[test]
    fn unknown_streams_keep_the_raw_line() {
        let doc = "<Objs xmlns=\"http://schemas.microsoft.com/powershell/2004/04\"><S S=\"output\">x</S></Objs>\n";
        assert_eq!(filtered(&["#< CLIXML\n", doc]), format!("#< CLIXML\n{doc}"));
    }

    /// pwsh 7 wraps the same records in VT sequences, escaped as `_x001B_`.
    /// Decoding them back into a raw ESC byte only stays invisible because the
    /// capture sanitizer runs after the decoder.
    #[test]
    fn pwsh7_vt_escapes_are_stripped_after_decoding() {
        let doc = r##"#< CLIXML
<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">careful</S><S S="Error">_x001B_[31;1mGet-Item: _x001B_[31;1mCannot find path 'C:\nope' because it does not exist._x001B_[0m_x000D__x000A_</S></Objs>
"##;
        let out = filtered(&[doc]);
        assert_eq!(
            out,
            "careful\nGet-Item: Cannot find path 'C:\\nope' because it does not exist.\n"
        );
        assert!(!out.contains('\u{1b}'), "{out:?}");
        assert!(!out.contains("[31;1m"), "{out:?}");
    }

    #[test]
    fn astral_characters_are_joined_from_surrogate_escapes() {
        let doc = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">emoji _xD83D__xDE00_ ok</S></Objs>
"##;
        assert_eq!(filtered(&[doc]), "emoji \u{1F600} ok\n");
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
