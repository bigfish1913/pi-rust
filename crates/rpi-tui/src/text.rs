//! Text component for simple text rendering.

use std::sync::{Arc, Mutex};

use std::any::Any;

use super::component::{Component, RenderedDocument};

/// Simple text component with optional padding.
pub struct Text {
    content: Mutex<String>,
    padding_x: usize,
    padding_y: usize,
    /// Render cache keyed by (width, theme revision). A finalized `Text` row is
    /// re-rendered on every repaint of a long transcript; caching the wrapped
    /// lines keeps that cheap. Mirrors upstream `Text.cachedText/cachedLines`.
    cache: Mutex<Option<TextCache>>,
}

#[derive(Clone)]
struct TextCache {
    width: usize,
    theme_revision: u64,
    lines: Arc<Vec<String>>,
}

impl Text {
    /// Create a new text component.
    pub fn new(content: impl Into<String>, padding_x: usize, padding_y: usize) -> Self {
        Self {
            content: Mutex::new(content.into()),
            padding_x,
            padding_y,
            cache: Mutex::new(None),
        }
    }

    /// Set the text content.
    pub fn set_text(&self, text: impl Into<String>) {
        if let Ok(mut content) = self.content.lock() {
            *content = text.into();
            if let Ok(mut cache) = self.cache.lock() {
                *cache = None;
            }
        }
    }

    /// Get the text content.
    pub fn get_text(&self) -> String {
        self.content.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl Text {
    fn shared_lines(&self, width: usize) -> Arc<Vec<String>> {
        // Hold content through cache lookup/publication so a setter cannot
        // publish new content while an old render is still being cached.
        let content = self.content.lock().unwrap_or_else(|e| e.into_inner());
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let theme_revision = crate::theme::theme_revision();

        if let Some(cached) = cache.as_ref() {
            if cached.width == width && cached.theme_revision == theme_revision {
                return Arc::clone(&cached.lines);
            }
        }

        let mut lines = Vec::new();

        // Add top padding
        for _ in 0..self.padding_y {
            lines.push(String::new());
        }

        // Render each line with horizontal padding, WORD-WRAPPING to the
        // content width (pi text.ts: wrapTextWithAnsi) instead of truncating —
        // long model output flows onto continuation lines rather than being
        // cut. Each wrapped line carries the padding prefix (matching pi's
        // per-line padding).
        let pad = " ".repeat(self.padding_x);
        let content_width = width.saturating_sub(self.padding_x).max(1);
        if !content.is_empty() {
            let wrapped = crate::utils::wrap_text_with_ansi(&content, content_width);
            for wl in wrapped {
                if self.padding_x > 0 {
                    lines.push(format!("{pad}{wl}"));
                } else {
                    lines.push(wl);
                }
            }
        }

        // Add bottom padding
        for _ in 0..self.padding_y {
            lines.push(String::new());
        }

        if lines.is_empty() {
            lines.push(String::new());
        }

        let lines = Arc::new(lines);
        *cache = Some(TextCache {
            width,
            theme_revision,
            lines: Arc::clone(&lines),
        });
        lines
    }
}

impl Component for Text {
    fn render(&self, width: usize) -> Vec<String> {
        self.shared_lines(width).as_ref().clone()
    }

    fn render_document(&self, width: usize) -> RenderedDocument {
        RenderedDocument::from_shared(self.shared_lines(width))
    }

    fn invalidate(&self) {
        if let Ok(_content) = self.content.lock() {
            if let Ok(mut cache) = self.cache.lock() {
                *cache = None;
            }
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Component;

    #[test]
    fn shared_rows_reuse_and_regenerate_on_mutation_and_width() {
        let text = Text::new("abcdefgh", 0, 0);
        let first = text.shared_lines(80);
        let _document = text.render_document(80);
        assert!(Arc::ptr_eq(&first, &text.shared_lines(80)));
        assert_eq!(first.as_ref(), &text.render(80));
        let narrow = text.shared_lines(4);
        assert!(!Arc::ptr_eq(&first, &narrow));
        assert_eq!(narrow.as_ref(), &vec!["abcd", "efgh"]);
        text.set_text("new text");
        let changed = text.shared_lines(80);
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(changed.as_ref(), &vec!["new text"]);
        text.invalidate();
        let refreshed = text.shared_lines(80);
        assert!(!Arc::ptr_eq(&changed, &refreshed));
        assert_eq!(changed.as_ref(), refreshed.as_ref());
    }

    /// Regression: rendering a line wider than the layout column used to
    /// byte-slice `padded[..width]` and panic mid-character on multi-byte
    /// chars — "end byte index 120 is not a char boundary; it is inside
    /// '⏎' (bytes 119..122)". Truncation must never split a char: it keeps
    /// whole chars whose visible width fits the column.
    #[test]
    fn render_truncates_multibyte_at_char_boundary() {
        let t = Text::new("x⏎y", 0, 0);
        // Width 1: only 'x' fits (the 3-byte ⏎ is dropped whole, never split).
        let out = t.render(1);
        assert_eq!(out[0], "x");
        // Width 2: 'x' + '⏎' (⏎ is visible-width 1) — whole chars only.
        let out = t.render(2);
        assert_eq!(out[0], "x⏎");
        // Width 3: everything fits unchanged.
        let out = t.render(3);
        assert_eq!(out[0], "x⏎y");
    }

    #[test]
    fn render_keeps_ansi_and_truncates() {
        let styled = "\x1b[31mred\x1b[0m text";
        let t = Text::new(styled, 0, 0);
        let out = t.render(3);
        // No panic on ANSI content; visible width respected.
        assert!(crate::ansi::visible_width(&out[0]) <= 3);
    }

    #[test]
    fn multiline_ansi_preserves_sgr_across_newlines_and_wraps_within_width() {
        let styled = "\x1b[38;5;244mfirst line\nsecond line\n\nfourth line wraps here\x1b[0m";
        let t = Text::new(styled, 1, 0);
        let width = 16;
        let out = t.render(width);
        // Expect: " first line", " second line", blank line, wrapped " fourth line..."
        assert!(out.len() >= 5, "expected wrapped lines, got: {out:?}");
        for (idx, line) in out.iter().enumerate() {
            assert!(
                crate::ansi::visible_width(line) <= width,
                "row {idx} exceeds width {width}: {line:?}"
            );
            let plain = crate::ansi::strip_ansi(line);
            if !plain.trim().is_empty() {
                assert!(
                    line.contains("\x1b[38;5;244m"),
                    "row {idx} lost SGR foreground across newline/wrap: {line:?}"
                );
                assert!(
                    line.contains("\x1b[0m"),
                    "row {idx} did not close SGR cleanly: {line:?}"
                );
            }
        }
        assert_eq!(crate::ansi::strip_ansi(&out[0]), " first line");
        assert_eq!(crate::ansi::strip_ansi(&out[1]), " second line");
        assert_eq!(crate::ansi::strip_ansi(&out[2]).trim(), "");
    }

    #[test]
    fn empty_text_preserves_single_empty_row_without_padding_spaces() {
        let t = Text::new("", 2, 0);
        assert_eq!(t.render(40), vec![""]);
    }
}
