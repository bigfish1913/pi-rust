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
//! text it cannot render: an unparsable or partially handled document, an
//! unknown stream, and a document no marker announced all pass through
//! untouched, marker included.

use crate::shell_output::{sanitize_and_strip_cr, CaptureStream, ChunkFilter};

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

impl ClixmlFilter {
    fn push_stderr(&mut self, chunk: String) -> String {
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
}

impl ChunkFilter for ClixmlFilter {
    fn push(&mut self, stream: CaptureStream, chunk: String) -> String {
        match stream {
            // PowerShell serializes the CLIXML envelope on stderr. stdout is
            // passed through untouched so its chunks cannot split a document
            // line when the two pipes are drained concurrently.
            CaptureStream::Stdout => chunk,
            CaptureStream::Stderr => self.push_stderr(chunk),
        }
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

    fn requires_stream_tags(&self) -> bool {
        true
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
    // Only a marker-announced document is an envelope we may rewrite. A
    // command's own XML sample carries no reliable transport signal, and a
    // document that does not decode completely is preserved verbatim instead
    // of having its handled records consumed and the rest lost.
    let trimmed = doc.trim();
    let decoded = (*marker_pending && trimmed.starts_with("<Objs"))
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
        Some(Decoded::NotOutput) => {
            *marker_pending = false;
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

/// Parse the opening tag at the start of `text`: element name, offset just
/// past `>`, and whether it is self-closing.
fn parse_open_tag(text: &str) -> Option<(&str, usize, bool)> {
    let body = text.strip_prefix('<')?;
    let name_len = body
        .bytes()
        .take_while(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
        })
        .count();
    if name_len == 0 {
        return None;
    }
    let bytes = body.as_bytes();
    let mut quote: Option<u8> = None;
    for (index, byte) in bytes.iter().enumerate().skip(name_len) {
        match quote {
            Some(open) if *byte == open => quote = None,
            Some(_) => {}
            None if *byte == b'"' || *byte == b'\'' => quote = Some(*byte),
            None if *byte == b'>' => {
                let self_closing = index > 0 && bytes[index - 1] == b'/';
                return Some((&body[..name_len], index + 2, self_closing));
            }
            None if *byte == b'<' => return None,
            None => {}
        }
    }
    None
}

/// Value of the attribute `key` inside one opening tag. The complete attribute
/// list is validated first: malformed or duplicate attributes make the tag
/// unsupported rather than silently taking the first match.
fn xml_attr<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    if bytes.first() != Some(&b'<') || bytes.last() != Some(&b'>') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len()
        && !bytes[index].is_ascii_whitespace()
        && !matches!(bytes[index], b'>' | b'/')
    {
        index += 1;
    }
    let mut seen: Vec<&'a str> = Vec::new();
    let mut found = None;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        if bytes[index] == b'>' {
            if index + 1 != bytes.len() {
                return None;
            }
            break;
        }
        if bytes[index] == b'/' {
            if index + 2 != bytes.len() || bytes[index + 1] != b'>' {
                return None;
            }
            break;
        }
        let key_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'>' | b'/' | b'<' | b'"' | b'\'')
        {
            index += 1;
        }
        if index == key_start {
            return None;
        }
        let attr_key = &tag[key_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            return None;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || !matches!(bytes[index], b'"' | b'\'') {
            return None;
        }
        let quote = bytes[index];
        index += 1;
        let value_start = index;
        while index < bytes.len() && bytes[index] != quote {
            if bytes[index] == b'<' {
                return None;
            }
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        let value = &tag[value_start..index];
        index += 1;
        if seen.contains(&attr_key) {
            return None;
        }
        seen.push(attr_key);
        if attr_key == key {
            found = Some(value);
        }
    }
    found
}

/// Offset just past the closing tag of the element that opens at `text[0]`.
/// Every nested tag must be balanced and named like its opening tag.
fn element_end(text: &str, open_end: usize) -> Option<usize> {
    let (root, _, _) = parse_open_tag(text)?;
    let mut stack: Vec<&str> = vec![root];
    let mut pos = open_end;
    while pos < text.len() {
        let lt = text[pos..].find('<')?;
        let index = pos + lt;
        if text[index..].starts_with("</") {
            let close_len = text[index..].find('>')?;
            let close_name = text[index + 2..index + close_len].trim();
            if stack.pop() != Some(close_name) {
                return None;
            }
            if stack.is_empty() {
                return Some(index + close_len + 1);
            }
            pos = index + close_len + 1;
        } else {
            let (child, end, self_closing) = parse_open_tag(&text[index..])?;
            if !self_closing {
                stack.push(child);
            }
            pos = index + end;
        }
    }
    None
}

/// Extract the text streams from one complete CLIXML document.
///
/// Every top-level record and the whole envelope are validated before any
/// text is consumed: a document that is unclosed, carries trailing bytes, or
/// holds a record whose stream this filter cannot render returns `None`, so
/// the caller keeps the raw line instead of losing the unhandled part.
fn decode_doc(doc: &str) -> Option<Decoded> {
    if !doc.ends_with("</Objs>") {
        return None;
    }
    let body_end = doc.len().checked_sub("</Objs>".len())?;
    let (name, open_end, self_closing) = parse_open_tag(doc)?;
    if name != "Objs" || self_closing || open_end > body_end {
        return None;
    }
    if xml_attr(&doc[..open_end], "xmlns") != Some(NAMESPACE) {
        return None;
    }
    let mut decoded = String::new();
    let mut text_streams = 0usize;
    let mut records = 0usize;
    let mut rest = doc.get(open_end..body_end)?;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (element, element_open_end, self_closing) = parse_open_tag(rest)?;
        if !matches!(element, "S" | "Obj") {
            return None;
        }
        let end = if self_closing {
            element_open_end
        } else {
            element_end(rest, element_open_end)?
        };
        let stream = xml_attr(&rest[..element_open_end], "S")?;
        records += 1;
        if element == "S" && is_text_stream(stream) {
            let inner = if self_closing {
                ""
            } else {
                let inner_end = end.checked_sub(element.len() + 3)?;
                if element_open_end > inner_end {
                    return None;
                }
                rest.get(element_open_end..inner_end)?
            };
            if inner.contains('<') {
                return None;
            }
            let text = decode_text(inner);
            if !text.is_empty() {
                if !decoded.is_empty() && !decoded.ends_with('\n') {
                    // A record without a line ending of its own would run into
                    // the next one; pwsh 7's warning record carries none.
                    decoded.push('\n');
                }
                decoded.push_str(&text);
            }
            text_streams += 1;
        } else if is_ignorable_stream(stream) {
            // progress / information: handled, no output
        } else {
            return None;
        }
        rest = &rest[end..];
    }
    if records == 0 {
        return None;
    }
    if text_streams > 0 {
        Some(Decoded::Text(decoded))
    } else {
        Some(Decoded::NotOutput)
    }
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
        let streams: Vec<(CaptureStream, &str)> = chunks
            .iter()
            .map(|chunk| (CaptureStream::Stderr, *chunk))
            .collect();
        filtered_streams(&streams)
    }

    fn filtered_streams(chunks: &[(CaptureStream, &str)]) -> String {
        let mut filter = ClixmlFilter::default();
        let mut out = String::new();
        for (stream, chunk) in chunks {
            out.push_str(&filter.push(*stream, (*chunk).to_owned()));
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
        // Without the marker the document is caller text, not an envelope.
        assert_eq!(filtered(&[WARNING_DOC]), WARNING_DOC);
        assert_eq!(filtered(&["#< CLIXML\n", WARNING_DOC]), "careful\n");
    }

    #[test]
    fn marker_and_document_may_be_split_by_stdout() {
        // The marker arrives on stderr, then stdout, then the document.
        let doc = format!("{WARNING_DOC}\n");
        let out = filtered_streams(&[
            (CaptureStream::Stderr, "#< CLIXML\n"),
            (CaptureStream::Stdout, "done\n"),
            (CaptureStream::Stderr, &doc),
        ]);
        assert_eq!(out, "done\ncareful\n");
    }

    #[test]
    fn stdout_interleaved_inside_a_clixml_line_does_not_corrupt_the_document() {
        let split = PROGRESS_DOC.len() / 2;
        let tail = format!("{}\n", &PROGRESS_DOC[split..]);
        let out = filtered_streams(&[
            (CaptureStream::Stderr, "#< CLIXML\n"),
            (CaptureStream::Stderr, &PROGRESS_DOC[..split]),
            (CaptureStream::Stdout, "done\n"),
            (CaptureStream::Stderr, &tail),
        ]);
        assert_eq!(out, "done\n");
    }

    #[test]
    fn stdout_marker_text_is_not_decoded() {
        let line = format!("#< CLIXML\n{WARNING_DOC}\n");
        let out = filtered_streams(&[(CaptureStream::Stdout, &line)]);
        assert_eq!(out, line);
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
        let doc = r##"#< CLIXML
<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">a&lt;b&gt; &amp;c &#65; &#x42; _x0043_ _x000D__x000A_</S></Objs>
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
        let doc = r##"#< CLIXML
<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">emoji _xD83D__xDE00_ ok</S></Objs>
"##;
        assert_eq!(filtered(&[doc]), "emoji \u{1F600} ok\n");
    }

    #[test]
    fn oversized_unterminated_document_fails_open() {
        let mut filter = ClixmlFilter::default();
        let mut out = filter.push(CaptureStream::Stderr, "#< CLIXML\n".to_owned());
        out.push_str(&filter.push(
            CaptureStream::Stderr,
            format!("<Objs {}", "x".repeat(MAX_PENDING_BYTES + 1)),
        ));
        out.push_str(&filter.finish());
        assert!(out.contains("#< CLIXML"), "marker lost");
        assert!(out.contains("xxxx"), "raw bytes lost");
    }

    #[test]
    fn trailing_marker_and_partial_document_are_flushed() {
        assert_eq!(filtered(&["#< CLIXML"]), "#< CLIXML\n");
        assert_eq!(
            filtered(&["#< CLIXML\n", WARNING_DOC]),
            "careful\n",
            "a marker with its complete document still decodes at end of stream"
        );
        assert_eq!(
            filtered(&[WARNING_DOC]),
            WARNING_DOC,
            "a markerless document is caller text"
        );
    }

    #[test]
    fn document_without_a_marker_is_preserved() {
        // No reliable transport signal: a caller's own XML sample must not be
        // rewritten, even when it names PowerShell's namespace.
        let line = format!("{WARNING_DOC}\n");
        assert_eq!(filtered(&[&line]), line);
    }

    #[test]
    fn incomplete_opening_tag_is_preserved_without_panicking() {
        let doc = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"</Objs>"##;
        let raw = format!("#< CLIXML\n{doc}\n");
        assert_eq!(filtered(&[&raw]), raw);
    }

    #[test]
    fn duplicate_stream_attributes_preserve_the_document() {
        let doc = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning" S="output">test</S></Objs>"##;
        let raw = format!("#< CLIXML\n{doc}\n");
        assert_eq!(filtered(&[&raw]), raw);
    }

    /// Owner review case 1: a text record followed by a record the decoder
    /// cannot render must keep the whole envelope instead of returning only
    /// the handled prefix.
    #[test]
    fn mixed_unhandled_object_preserves_the_whole_envelope() {
        let doc = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">careful</S><Obj S="output" RefId="0"><ToString>important</ToString></Obj></Objs>"##;
        let raw = format!("#< CLIXML\n{doc}\n");
        let out = filtered(&[&raw]);
        assert_eq!(out, raw, "partially decoded document lost text: {out}");
        assert!(out.contains("important"), "{out}");
    }

    /// Owner review case 2: a marked document without its closing tag and with
    /// trailing text must preserve both the record text and the trailing bytes.
    #[test]
    fn unterminated_document_with_trailing_text_is_preserved() {
        let doc = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">oops</S>tail must survive"##;
        let raw = format!("#< CLIXML\n{doc}\n");
        let out = filtered(&[&raw]);
        assert_eq!(out, raw, "unterminated document lost text: {out}");
        assert!(out.contains("tail must survive"), "{out}");
    }

    /// Owner review case 3: a namespaced document without a marker must not be
    /// rewritten.
    #[test]
    fn namespaced_document_without_marker_is_preserved() {
        let line = format!("{WARNING_DOC}\n");
        assert_eq!(filtered(&[&line]), line);
    }

    #[test]
    fn trailing_bytes_after_a_complete_document_are_preserved() {
        let doc = format!("{WARNING_DOC}tail\n");
        let raw = format!("#< CLIXML\n{doc}");
        assert_eq!(filtered(&[&raw]), raw);
    }

    #[test]
    fn document_with_an_extra_root_or_stray_text_is_preserved() {
        let extra_root = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">a</S></Objs><Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">b</S></Objs>"##;
        let raw = format!("#< CLIXML\n{extra_root}\n");
        assert_eq!(filtered(&[&raw]), raw);
        let stray = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04">stray<S S="warning">a</S></Objs>"##;
        let raw = format!("#< CLIXML\n{stray}\n");
        assert_eq!(filtered(&[&raw]), raw);
    }

    #[test]
    fn document_with_unknown_stream_next_to_a_text_record_is_preserved() {
        let doc = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">careful</S><S S="output">x</S></Objs>"##;
        let raw = format!("#< CLIXML\n{doc}\n");
        assert_eq!(filtered(&[&raw]), raw);
    }

    /// Preview and full-output spill must agree for a preserved envelope.
    #[tokio::test]
    async fn preserved_envelopes_reach_preview_and_spill_identically() {
        use crate::env::ExecutionEnv;
        use crate::in_memory::{InMemoryExecutionEnv, ShellScript};
        use crate::shell_output::{execute_shell_with_capture_filtered, ShellCaptureOptions};

        let memory = std::sync::Arc::new(InMemoryExecutionEnv::new());
        let mixed = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning">careful</S><Obj S="output" RefId="0"><ToString>important</ToString></Obj></Objs>"##;
        let unterminated = r##"<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="Error">oops</S>tail must survive"##;
        let incomplete_open =
            r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"</Objs>"##;
        let duplicate_stream = r##"<Objs xmlns="http://schemas.microsoft.com/powershell/2004/04"><S S="warning" S="output">test</S></Objs>"##;
        let markerless = WARNING_DOC;
        let stderr = format!(
            "#< CLIXML\n{mixed}\n#< CLIXML\n{unterminated}\n{markerless}\n#< CLIXML\n{incomplete_open}\n#< CLIXML\n{duplicate_stream}\n"
        );
        // Exceed the default line limit so the capture writes a spill file too.
        let stdout: String = (0..2100).map(|index| format!("line {index}\n")).collect();
        memory
            .register_shell(
                "probe",
                ShellScript {
                    stdout,
                    stderr: stderr.clone(),
                    exit_code: 0,
                    delay_ms: None,
                },
            )
            .await;
        let env: std::sync::Arc<dyn ExecutionEnv> = memory;
        let mut filter = ClixmlFilter::default();
        let capture = execute_shell_with_capture_filtered(
            &env,
            "probe",
            ShellCaptureOptions::default(),
            &mut filter,
        )
        .await
        .expect("capture");
        let path = capture
            .full_output_path
            .clone()
            .expect("large output spills");
        let spilled = env
            .read_text_file(&path.to_string_lossy(), None)
            .await
            .expect("read spill");
        for (name, text) in [("preview", &capture.output), ("spill", &spilled)] {
            for needle in [
                "important",
                "tail must survive",
                markerless,
                incomplete_open,
                duplicate_stream,
            ] {
                assert!(text.contains(needle), "{name} lost {needle:?}: {text}");
            }
            assert!(
                text.matches("#< CLIXML").count() >= 4,
                "{name} lost a marker: {text}"
            );
        }
        // The two preserved envelopes were neither decoded nor truncated away.
        assert!(
            capture.output.contains("careful") && spilled.contains("careful"),
            "preview/spill disagree: {spilled}"
        );
    }
}
