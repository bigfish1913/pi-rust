//! Utilities for TUI rendering.
//!
//! Provides functions for text manipulation with ANSI awareness.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The widest display unit (grapheme cluster) in `text`, in cells.
///
/// A column narrower than this cannot be rendered: a two-cell glyph (CJK,
/// emoji) never fits in a single cell, so `wrap_text_with_ansi` would emit a
/// two-cell line inside a one-cell column and break the grid. The unit is a
/// grapheme cluster, not a scalar: `👩‍💻` is one two-cell unit, while measuring
/// its scalars would score `👩` and `💻` separately and could size the column
/// for half of a sequence that cannot be split.
pub fn widest_char_width(text: &str) -> usize {
    let per_cluster = text
        .graphemes(true)
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(1);
    // Keep the per-scalar fallback for text the cluster model under-measures.
    let per_scalar = text
        .chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .max()
        .unwrap_or(1);
    per_cluster.max(per_scalar).max(1)
}

/// Get the visible width of a string, ignoring ANSI escape sequences.
pub fn visible_width(s: &str) -> usize {
    if s.contains("\x1b_") || s.contains("\x1b]") {
        return crate::ansi::visible_width(s);
    }
    let mut width = 0;
    let mut in_escape = false;
    let mut chars = s.chars().peekable();
    // The visible text between escape sequences is measured as one span.
    // `UnicodeWidthStr` is not additive across grapheme boundaries: ZWJ and
    // VS16 sequences, and script ligatures such as Arabic Lam-Alef, are
    // narrower (or wider) as a whole than as a sum of their scalars, so
    // summing per scalar mis-measured the string it was sizing.
    let mut span = String::new();

    while let Some(c) = chars.next() {
        if in_escape {
            // Check for OSC sequences (ends with BEL or ST)
            if c == '\x07' {
                in_escape = false;
            } else if c == '\\' && chars.peek() == Some(&'\\') {
                chars.next();
                in_escape = false;
            }
            // CSI sequences end with a byte in 0x40-0x7E
            else if ('@'..='~').contains(&c) && c != '[' {
                in_escape = false;
            }
            // OSC ] ... (ends with BEL or ST)
            else if c == ']' {
                // Skip until BEL or ST
                while let Some(&next) = chars.peek() {
                    if next == '\x07' {
                        chars.next();
                        in_escape = false;
                        break;
                    } else if next == '\x1b' {
                        chars.next();
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                            in_escape = false;
                            break;
                        }
                    } else {
                        chars.next();
                    }
                }
            }
            continue;
        }

        if c == '\x1b' {
            in_escape = true;
            width += UnicodeWidthStr::width(span.as_str());
            span.clear();
            continue;
        }

        // Skip other control characters
        if c < ' ' || c == '\x7f' {
            continue;
        }

        span.push(c);
    }

    width + UnicodeWidthStr::width(span.as_str())
}

/// Slice a string by column positions, accounting for ANSI codes.
/// Returns the portion of the string that fits within start_col..end_col.
pub fn slice_by_column(s: &str, start_col: usize, max_cols: usize, pad: bool) -> String {
    let mut result = String::new();
    let mut col = 0;
    let mut in_escape = false;
    let mut pending_styles = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];

        if in_escape {
            pending_styles.push(c);

            // Check for sequence end
            if c == '\x07' {
                in_escape = false;
            } else if c == '\\' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                pending_styles.push('\\');
                i += 1;
                in_escape = false;
            } else if ('@'..='~').contains(&c) && c != '[' {
                in_escape = false;
            }
            // OSC sequence
            else if c == ']' {
                while i + 1 < chars.len() {
                    i += 1;
                    let next = chars[i];
                    pending_styles.push(next);
                    if next == '\x07' {
                        in_escape = false;
                        break;
                    } else if next == '\x1b' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                        i += 1;
                        pending_styles.push('\\');
                        in_escape = false;
                        break;
                    }
                }
            }
            i += 1;
            continue;
        }

        if c == '\x1b' {
            in_escape = true;
            pending_styles.push(c);
            i += 1;
            continue;
        }

        // Skip control characters
        if c < ' ' || c == '\x7f' {
            i += 1;
            continue;
        }

        // Get grapheme width
        let char_width = UnicodeWidthStr::width(c.to_string().as_str());

        // Check if we're at or past start_col
        if col >= start_col && col < start_col + max_cols {
            // Add pending styles before the character
            if !pending_styles.is_empty() {
                result.push_str(&pending_styles);
                pending_styles.clear();
            }
            result.push(c);
        }

        col += char_width;
        i += 1;
    }

    // Pad if needed
    if pad && col < start_col + max_cols {
        let padding = start_col + max_cols - col;
        for _ in 0..padding {
            result.push(' ');
        }
    }

    result
}

/// Truncate a string to fit within a maximum width.
/// Returns the truncated string with optional suffix.
pub fn truncate_to_width(s: &str, max_width: usize, suffix: &str) -> String {
    if max_width == 0 {
        return String::new();
    }

    let width = visible_width(s);
    if width <= max_width {
        return s.to_string();
    }

    let suffix_width = visible_width(suffix);
    let target_width = max_width.saturating_sub(suffix_width);

    if target_width == 0 {
        return suffix.to_string();
    }

    // Check if input has ANSI codes
    let has_ansi = s.contains("\x1b");

    let mut result = String::new();
    let mut current_width = 0;
    let mut in_escape = false;
    let mut style_stack = String::new();

    for c in s.chars() {
        if in_escape {
            style_stack.push(c);
            if c == '\x07' || (('@'..='~').contains(&c) && c != '[') {
                in_escape = false;
            }
            continue;
        }

        if c == '\x1b' {
            in_escape = true;
            style_stack.push(c);
            continue;
        }

        if c < ' ' || c == '\x7f' {
            continue;
        }

        let char_width = UnicodeWidthStr::width(c.to_string().as_str());
        if current_width + char_width > target_width {
            break;
        }

        if !style_stack.is_empty() {
            result.push_str(&style_stack);
            style_stack.clear();
        }
        result.push(c);
        current_width += char_width;
    }

    // Add suffix
    result.push_str(suffix);

    // Only reset style if input had ANSI codes
    if has_ansi {
        result.push_str("\x1b[0m");
    }
    result
}

/// Strip ANSI escape sequences from a string.
pub fn strip_ansi(s: &str) -> String {
    if s.contains("\x1b_") || s.contains("\x1b]") {
        return crate::ansi::strip_ansi(s);
    }
    let mut result = String::new();
    let mut in_escape = false;
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if in_escape {
            // OSC ends with BEL or ST
            if c == '\x07' {
                in_escape = false;
            } else if c == '\\' && chars.peek() == Some(&'\\') {
                chars.next();
                in_escape = false;
            }
            // CSI ends with byte in 0x40-0x7E
            else if ('@'..='~').contains(&c) && c != '[' {
                in_escape = false;
            }
            // OSC
            else if c == ']' {
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '\x07' {
                        break;
                    } else if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
                in_escape = false;
            }
            continue;
        }

        if c == '\x1b' {
            in_escape = true;
            continue;
        }

        result.push(c);
    }

    result
}

/// One wrap unit: a run of visible graphemes of the same kind with the ANSI
/// escape sequences seen before them kept inline.
struct WrapToken {
    text: String,
    width: usize,
    space: bool,
}

enum WrapAtom<'a> {
    Escape(&'a str),
    Grapheme(&'a str),
}

/// Bytes after the ESC byte that belong to the same escape sequence.
///
/// Mirrors `ansi::for_each_visible_char`: CSI runs to its final byte, OSC/DCS/
/// APC/PM/SOS runs to BEL or ST, and the two-byte designations take one more
/// character. A terminated sequence is one zero-width atom.
fn escape_tail_len(after_esc: &str) -> usize {
    let mut chars = after_esc.char_indices();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    match first {
        '[' => {
            for (idx, c) in after_esc.char_indices().skip(1) {
                if c.is_ascii() && (0x40..=0x7e).contains(&(c as u8)) {
                    return idx + c.len_utf8();
                }
            }
            after_esc.len()
        }
        ']' | '_' | 'P' | '^' => {
            let mut chars = after_esc.char_indices().skip(1).peekable();
            while let Some((idx, c)) = chars.next() {
                if c == '\x07' || c == '\u{9c}' {
                    return idx + c.len_utf8();
                }
                if c == '\x1b' {
                    if let Some(&(next_idx, next)) = chars.peek() {
                        if next == '\\' {
                            return next_idx + next.len_utf8();
                        }
                    }
                }
            }
            after_esc.len()
        }
        '(' | ')' => after_esc
            .char_indices()
            .nth(1)
            .map(|(idx, c)| idx + c.len_utf8())
            .unwrap_or(after_esc.len()),
        _ => first.len_utf8(),
    }
}

/// Split one logical line into escape sequences and visible grapheme clusters.
/// Control characters other than the escape introducer are dropped.
fn wrap_atoms(s: &str) -> Vec<WrapAtom<'_>> {
    let mut atoms = Vec::new();
    let mut offset = 0;
    while offset < s.len() {
        let rest = &s[offset..];
        if rest.starts_with('\x1b') {
            let end = offset + 1 + escape_tail_len(&rest[1..]);
            atoms.push(WrapAtom::Escape(&s[offset..end]));
            offset = end;
            continue;
        }
        let grapheme = rest.graphemes(true).next().unwrap_or(rest);
        if !grapheme.chars().all(|c| c < ' ' || c == '\x7f') {
            atoms.push(WrapAtom::Grapheme(grapheme));
        }
        offset += grapheme.len();
    }
    atoms
}

/// CJK scripts that may break between any two graphemes (Pi's `cjkBreakRegex`).
fn is_cjk_break_char(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF
        | 0x2E80..=0x2EFF
        | 0x2F00..=0x2FDF
        | 0x3000..=0x303F
        | 0x3040..=0x309F
        | 0x30A0..=0x30FF
        | 0x3100..=0x312F
        | 0x3130..=0x318F
        | 0x31A0..=0x31BF
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA960..=0xA97F
        | 0xAC00..=0xD7AF
        | 0xD7B0..=0xD7FF
        | 0xF900..=0xFAFF
        | 0x1B000..=0x1B16F
        | 0x20000..=0x2A6DF
        | 0x2A700..=0x2EBEF
        | 0x2F800..=0x2FA1F
        | 0x30000..=0x3134F
    )
}

/// Split a logical line into word, space and single-CJK-grapheme tokens.
fn wrap_tokens(line: &str) -> Vec<WrapToken> {
    let mut tokens: Vec<WrapToken> = Vec::new();
    let mut pending = String::new();
    let mut current: Option<WrapToken> = None;
    for atom in wrap_atoms(line) {
        match atom {
            WrapAtom::Escape(sequence) => pending.push_str(sequence),
            WrapAtom::Grapheme(grapheme) => {
                let width = UnicodeWidthStr::width(grapheme);
                let space = grapheme == " ";
                let cjk =
                    !space && width > 0 && grapheme.chars().next().is_some_and(is_cjk_break_char);
                if cjk {
                    if let Some(done) = current.take() {
                        tokens.push(done);
                    }
                    let mut text = std::mem::take(&mut pending);
                    text.push_str(grapheme);
                    tokens.push(WrapToken {
                        text,
                        width,
                        space: false,
                    });
                    continue;
                }
                let same_kind = current.as_ref().is_some_and(|t| t.space == space);
                if !same_kind {
                    if let Some(done) = current.take() {
                        tokens.push(done);
                    }
                    current = Some(WrapToken {
                        text: String::new(),
                        width: 0,
                        space,
                    });
                }
                let token = current.as_mut().expect("token exists");
                token.text.push_str(&pending);
                pending.clear();
                token.text.push_str(grapheme);
                token.width += width;
            }
        }
    }
    match current.take() {
        Some(mut token) => {
            token.text.push_str(&pending);
            tokens.push(token);
        }
        None if !pending.is_empty() => match tokens.last_mut() {
            Some(last) => last.text.push_str(&pending),
            None => tokens.push(WrapToken {
                text: pending,
                width: 0,
                space: false,
            }),
        },
        None => {}
    }
    // Leading whitespace is indentation, not a breakable word separator.
    if tokens.len() > 1 && tokens[0].space && !tokens[1].space {
        let indent = tokens.remove(0);
        tokens[0].text.insert_str(0, &indent.text);
        tokens[0].width += indent.width;
    }
    tokens
}

/// Escape sequences contained in `text`, without the visible graphemes.
fn escape_sequences(text: &str) -> String {
    let mut out = String::new();
    for atom in wrap_atoms(text) {
        if let WrapAtom::Escape(sequence) = atom {
            out.push_str(sequence);
        }
    }
    out
}

/// Drop trailing spaces while keeping the escape sequences that surround them.
fn trim_trailing_spaces(line: &str) -> String {
    let atoms = wrap_atoms(line);
    let last_content = atoms
        .iter()
        .rposition(|atom| matches!(atom, WrapAtom::Grapheme(g) if *g != " "));
    let Some(last_content) = last_content else {
        return escape_sequences(line);
    };
    let mut out = String::new();
    for (index, atom) in atoms.iter().enumerate() {
        match atom {
            WrapAtom::Escape(sequence) => out.push_str(sequence),
            WrapAtom::Grapheme(g) if index <= last_content || *g != " " => out.push_str(g),
            WrapAtom::Grapheme(_) => {}
        }
    }
    out
}

fn push_wrapped_row(out: &mut Vec<String>, current: &mut String) {
    out.push(trim_trailing_spaces(current));
    current.clear();
}

/// Split input into logical rows, preserving the existing contract: CRLF and LF
/// end a row, a lone CR is dropped as a control, and a trailing LF does not add
/// a final empty row.
fn split_wrap_input_lines(s: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let mut end = index;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        lines.push(s[start..end].to_string());
        start = index + 1;
    }
    if start < s.len() || lines.is_empty() {
        lines.push(s[start..].to_string());
    }
    lines
}

fn wrap_one_line(line: &str, max_width: usize, out: &mut Vec<String>) {
    let tokens = wrap_tokens(line);
    if tokens.is_empty() {
        out.push(String::new());
        return;
    }
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut pushed = false;

    for token in tokens {
        if token.width == 0 {
            current.push_str(&token.text);
            continue;
        }
        if token.space {
            if current_width + token.width <= max_width {
                current.push_str(&token.text);
                current_width += token.width;
            } else if current_width > 0 {
                // The space is the break point: close the row without it but
                // keep the codes it carried (a style close often sits there).
                current.push_str(&escape_sequences(&token.text));
                push_wrapped_row(out, &mut current);
                current_width = 0;
                pushed = true;
            } else {
                // Whitespace wider than an empty row: keep only the codes.
                current.push_str(&escape_sequences(&token.text));
            }
            continue;
        }
        if token.width > max_width {
            // A single word longer than the row breaks at grapheme boundaries.
            if current_width > 0 {
                push_wrapped_row(out, &mut current);
                pushed = true;
            }
            let mut piece = std::mem::take(&mut current);
            let mut piece_width = 0usize;
            for atom in wrap_atoms(&token.text) {
                match atom {
                    WrapAtom::Escape(sequence) => piece.push_str(sequence),
                    WrapAtom::Grapheme(grapheme) => {
                        let width = UnicodeWidthStr::width(grapheme);
                        if piece_width > 0 && piece_width + width > max_width {
                            out.push(std::mem::take(&mut piece));
                            piece_width = 0;
                            pushed = true;
                        }
                        piece.push_str(grapheme);
                        piece_width += width;
                    }
                }
            }
            current = piece;
            current_width = piece_width;
            continue;
        }
        if current_width + token.width > max_width && current_width > 0 {
            push_wrapped_row(out, &mut current);
            current_width = 0;
            pushed = true;
        }
        current.push_str(&token.text);
        current_width += token.width;
    }

    if !current.is_empty() || current_width > 0 {
        push_wrapped_row(out, &mut current);
    } else if !pushed && !line.is_empty() {
        out.push(String::new());
    }
}

/// Wrap text to fit within a maximum width, preserving ANSI codes.
///
/// Breaks at whitespace like Pi's `wrapTextWithAnsi`: words that fit move to
/// the next row whole, the space at the break is dropped, trailing spaces are
/// trimmed, and only a word longer than the row itself breaks at grapheme
/// boundaries. CJK graphemes are individual tokens so they wrap between
/// characters. Iteration stays per grapheme cluster, so a two-column sequence
/// such as `👩‍💻` (ZWJ) or `👍🏽` (skin-tone modifier) is never split.
pub fn wrap_text_with_ansi(s: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![String::new()];
    }

    let mut lines = Vec::new();
    for line in split_wrap_input_lines(s) {
        wrap_one_line(&line, max_width, &mut lines);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }

    if s.contains('\x1b') {
        crate::line_diff::isolate_wrapped_lines(&mut lines);
    }
    lines
}

/// Get the grapheme segmenter for Unicode-aware text handling.
pub fn get_grapheme_segmenter() -> GraphemeSegmenter {
    GraphemeSegmenter
}

/// Grapheme segmenter wrapper.
pub struct GraphemeSegmenter;

impl GraphemeSegmenter {
    /// Segment a string into graphemes.
    pub fn segment<'a>(&'a self, s: &'a str) -> impl Iterator<Item = Grapheme<'a>> + 'a {
        s.graphemes(true).enumerate().map(|(idx, g)| Grapheme {
            segment: g,
            index: idx,
        })
    }
}

/// A grapheme cluster.
#[derive(Debug, Clone)]
pub struct Grapheme<'a> {
    pub segment: &'a str,
    pub index: usize,
}

/// Check if a character is whitespace.
pub fn is_whitespace_char(c: char) -> bool {
    c.is_whitespace() || c == '\t' || c == '\n' || c == '\r'
}

/// Get an OSC 8 hyperlink at a specific column position.
pub fn get_osc8_link_at_column(s: &str, column: usize) -> Option<String> {
    let mut col = 0;
    let mut in_escape = false;
    let mut in_osc8 = false;
    let mut osc8_link = String::new();
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if in_escape {
            if c == ']' {
                // OSC start - check for OSC 8
                let mut osc_content = String::new();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '\x07' {
                        break;
                    } else if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                    osc_content.push(next);
                }
                // OSC 8 format: 8;params;uri
                if osc_content.starts_with("8;") {
                    in_osc8 = true;
                    if let Some(uri_start) = osc_content.find(';').map(|i| i + 1) {
                        if uri_start < osc_content.len() {
                            osc8_link = osc_content[uri_start..].to_string();
                        }
                    }
                }
                in_escape = false;
                continue;
            } else if ('@'..='~').contains(&c) && c != '[' {
                in_escape = false;
            }
            continue;
        }

        if c == '\x1b' {
            in_escape = true;
            continue;
        }

        if c < ' ' || c == '\x7f' {
            continue;
        }

        if col == column && in_osc8 && !osc8_link.is_empty() {
            return Some(osc8_link);
        }

        col += UnicodeWidthStr::width(c.to_string().as_str());
    }

    None
}

/// Apply background color to a line, respecting existing styling.
pub fn apply_background_to_line(
    line: &str,
    width: usize,
    bg_fn: impl Fn(&str) -> String,
) -> String {
    let line_width = visible_width(line);
    let padding = " ".repeat(width.saturating_sub(line_width));
    let padded = format!("{}{}", line, padding);
    bg_fn(&padded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_visible_width() {
        assert_eq!(visible_width("Hello"), 5);
        assert_eq!(visible_width("\x1b[31mHello\x1b[0m"), 5);
        assert_eq!(visible_width("你好"), 4); // Chinese characters are wide
    }

    #[test]
    fn test_visible_width_measures_sequences_as_whole_spans() {
        // Each of these is one display unit of two columns. Summing the
        // scalars instead gave 4 for the ZWJ and skin-tone sequences and 1 for
        // the VS16 sequence, so callers sizing a column mis-measured the text.
        for seq in ["👩‍💻", "👍🏽", "❤️"] {
            assert_eq!(visible_width(seq), 2, "{seq:?} is a 2-column unit");
        }
        // A script ligature is narrower as a whole than as a sum of graphemes.
        assert_eq!(visible_width("لا"), 1);
        // The span restarts at an escape sequence, so styles do not merge the
        // text on either side of them into one measurement.
        assert_eq!(visible_width("\x1b[1m👩‍💻\x1b[0m"), 2);
        assert_eq!(visible_width("a\x1b[1m👩‍💻\x1b[0mb"), 4);
    }

    #[test]
    fn test_widest_char_width_uses_grapheme_clusters() {
        // The floor for a table column is the widest indivisible unit. `❤️` is
        // a 2-column unit whose widest scalar (U+2764) measures 1, so a column
        // floored on scalars would under-reserve it and the sequence would
        // spill past the cell border.
        assert_eq!(widest_char_width("❤️"), 2);
        assert_eq!(widest_char_width("👩‍💻"), 2);
        // A one-column ligature must not be inflated to two.
        assert_eq!(widest_char_width("لا"), 1);
        assert_eq!(widest_char_width("你好"), 2);
        assert_eq!(widest_char_width("abc"), 1);
        // A column can never be zero cells wide.
        assert_eq!(widest_char_width("\u{200b}"), 1);
    }

    #[test]
    fn test_wrap_text_never_splits_a_sequence() {
        for seq in ["👩‍💻", "👍🏽", "❤️"] {
            // Width 2 is the exact cluster width: it must fit on one line.
            let lines = wrap_text_with_ansi(&format!("a{seq}b"), 3);
            assert!(
                lines.iter().any(|l| l.contains(seq)),
                "{seq:?} was split: {lines:?}"
            );
            assert!(
                lines.iter().all(|l| visible_width(l) <= 3),
                "{seq:?} overflowed the wrap width: {lines:?}"
            );
        }
    }

    #[test]
    fn wrap_preserves_crlf_line_breaks() {
        // CRLF segments as one grapheme; dropping it as controls glued the
        // rows together ("firstsecond"), losing the newline contract the
        // per-char wrapper had.
        assert_eq!(
            wrap_text_with_ansi("first\r\nsecond", 80),
            ["first", "second"]
        );
        // A bare \r keeps the existing contract: dropped as a control.
        assert_eq!(wrap_text_with_ansi("first\rsecond", 80), ["firstsecond"]);
    }

    #[test]
    fn wrap_keeps_visible_tail_after_an_ansi_sequence_inside_a_cluster() {
        // A combining mark can share a cluster with the SGR terminator (`m` +
        // U+0301); consuming the whole cluster at the `m` lost the accent.
        let lines = wrap_text_with_ansi("a\x1b[31m\u{301}b", 80);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains('\u{301}'),
            "combining mark after SGR was dropped: {lines:?}"
        );
        // A sequence spanning clusters still terminates correctly.
        assert_eq!(
            strip_ansi(&wrap_text_with_ansi("\x1b[31mred\x1b[0m", 80).join("")),
            "red"
        );
    }

    #[test]
    fn test_truncate_to_width() {
        assert_eq!(truncate_to_width("Hello World", 5, ""), "Hello");
        assert_eq!(truncate_to_width("Hello World", 8, "..."), "Hello...");
    }

    #[test]
    fn test_strip_ansi() {
        assert_eq!(strip_ansi("\x1b[31mHello\x1b[0m"), "Hello");
        assert_eq!(strip_ansi("\x1b[1;31mWorld\x1b[0m"), "World");
    }

    #[test]
    fn test_wrap_text() {
        // Words that fit move to the next row whole; the break space is dropped.
        let lines = wrap_text_with_ansi("Hello World", 5);
        assert_eq!(lines, vec!["Hello", "World"]);
    }

    #[test]
    fn wrap_breaks_at_words_instead_of_splitting_them() {
        let text = "alpha beta gamma delta epsilon";
        let lines = wrap_text_with_ansi(text, 12);
        assert_eq!(lines, vec!["alpha beta", "gamma delta", "epsilon"]);
        assert!(
            lines.iter().all(|line| visible_width(line) <= 12),
            "{lines:?}"
        );
    }

    #[test]
    fn wrap_preserves_leading_indentation_without_a_blank_row() {
        let lines = wrap_text_with_ansi("    hello", 8);
        assert_eq!(lines, vec!["    hell", "o"]);
        assert!(
            lines.iter().all(|line| !line.trim().is_empty()),
            "{lines:?}"
        );
        assert!(
            lines.iter().all(|line| visible_width(line) <= 8),
            "{lines:?}"
        );
    }

    #[test]
    fn wrap_handles_repeated_osc_and_apc_markers() {
        let input = "\x1b]133;A\x07a".repeat(200);
        let lines = wrap_text_with_ansi(&input, 80);
        assert_eq!(strip_ansi(&lines.join("")), "a".repeat(200));
        assert!(lines.iter().all(|line| line.contains("\x1b]133;A\x07")));
        let apc = format!("{}x12\x1b\\", "\x1b_pi:m");
        let input = format!("{apc}a").repeat(200);
        let lines = wrap_text_with_ansi(&input, 80);
        assert_eq!(strip_ansi(&lines.join("")), "a".repeat(200));
        assert!(lines.iter().all(|line| line.contains(&apc)));
    }

    #[test]
    fn wrap_drops_the_break_space_and_trims_trailing_spaces() {
        assert_eq!(
            wrap_text_with_ansi("hello   world", 8),
            vec!["hello", "world"]
        );
        assert_eq!(wrap_text_with_ansi("alpha beta  ", 12), vec!["alpha beta"]);
        assert_eq!(wrap_text_with_ansi("  ", 1), vec![""]);
    }

    #[test]
    fn wrap_breaks_only_a_word_longer_than_the_row() {
        assert_eq!(
            wrap_text_with_ansi("ab abcdefghij cd", 4),
            vec!["ab", "abcd", "efgh", "ij", "cd"]
        );
    }

    #[test]
    fn wrap_breaks_cjk_runs_between_characters() {
        let text = "This is an example 中文汉字测试段落内容中文汉字测试段落内容.";
        let lines = wrap_text_with_ansi(text, 40);
        assert_eq!(
            lines,
            vec![
                "This is an example 中文汉字测试段落内容",
                "中文汉字测试段落内容."
            ]
        );
        assert!(lines.iter().all(|line| visible_width(line) <= 40));
    }

    #[test]
    fn wrap_keeps_ansi_styles_across_word_breaks() {
        let red = "\x1b[31m";
        let reset = "\x1b[0m";
        let input = format!("{red}hello world this is red{reset}");
        let lines = wrap_text_with_ansi(&input, 10);
        let plain: Vec<String> = lines.iter().map(|line| strip_ansi(line)).collect();
        assert_eq!(plain, vec!["hello", "world this", "is red"]);
        assert!(
            lines.iter().all(|line| line.contains(red)),
            "style lost on a wrapped row: {lines:?}"
        );
        assert!(lines
            .iter()
            .all(|line| line.ends_with("\x1b[0m\x1b]8;;\x07")));
    }

    #[test]
    fn wrap_keeps_a_style_close_dropped_with_the_break_space() {
        let lines = wrap_text_with_ansi("aaaa \x1b[31mred\x1b[39m  next", 8);
        let plain: Vec<String> = lines.iter().map(|line| strip_ansi(line)).collect();
        assert_eq!(plain, vec!["aaaa red", "next"]);
        assert!(lines[0].contains("\x1b[39m"), "{lines:?}");
        assert!(
            !lines[1].contains("\x1b[31m"),
            "dropped space re-opened red: {lines:?}"
        );
    }

    #[test]
    fn wrap_keeps_style_state_when_breaking_a_long_word() {
        let lines = wrap_text_with_ansi("\x1b[31mabcdefghij\x1b[0m", 4);
        let plain: Vec<String> = lines.iter().map(|line| strip_ansi(line)).collect();
        assert_eq!(plain, vec!["abcd", "efgh", "ij"]);
        assert!(
            lines.iter().all(|line| line.contains("\x1b[31m")),
            "style lost on a broken word: {lines:?}"
        );
    }

    #[test]
    fn wrap_handles_whitespace_wider_than_the_row() {
        let input = format!("\x1b[41m{}\x1b[0m", " ".repeat(20));
        let lines = wrap_text_with_ansi(&input, 10);
        assert!(
            lines.iter().all(|line| visible_width(line) <= 10),
            "{lines:?}"
        );
        assert_eq!(strip_ansi(&lines.join("")), "");
    }

    #[test]
    fn wrap_ignores_osc_markers_in_width() {
        let input = "\x1b]133;A\x07hello world";
        let lines = wrap_text_with_ansi(input, 5);
        let plain: Vec<String> = lines.iter().map(|line| strip_ansi(line)).collect();
        assert_eq!(plain, vec!["hello", "world"]);
        assert!(lines[0].contains("\x1b]133;A\x07"), "{lines:?}");
    }

    #[test]
    fn wrap_keeps_apc_markers_out_of_the_visible_width() {
        let marker = format!("{}x12\x1b\\", "\x1b_pi:m");
        let line = format!("hello world{marker}");
        let lines = wrap_text_with_ansi(&line, 6);
        let plain: Vec<String> = lines.iter().map(|line| strip_ansi(line)).collect();
        assert_eq!(plain, vec!["hello", "world"]);
        assert!(
            lines.iter().any(|line| line.contains(&marker)),
            "APC marker dropped: {lines:?}"
        );
        assert!(lines.iter().all(|line| visible_width(line) <= 6));
    }
}
