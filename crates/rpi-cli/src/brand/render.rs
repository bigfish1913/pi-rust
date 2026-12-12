//! 齿轮里嵌入终端提示符 `>_`，右侧是独立的 rPi 字标。
//! 每格用上下两个半块手绘，8 行高，给 80×24 首屏的上下文列表留出空间。

use rpi_tui::theme as current_theme;

const GEAR_COLS: usize = 18;
const WORD_COLS: usize = 25;
const GAP: &str = "    ";
/// 左边距与欢迎页正文一致。
const INSET: &str = " ";
const WORD_WIDTH: usize = INSET.len() + WORD_COLS;
pub const COLS: usize = WORD_WIDTH + GEAR_COLS + GAP.len();
pub const ROWS: usize = 8;

// 两部分只用单宽半块和空格，可以直接按字符数补齐。
const LOGO: [(&str, &str); ROWS] = [
    ("   ▄▄  ████  ▄▄", "          ▄▄▄▄▄▄▄▄    ▄▄▄"),
    ("  █████▀▀▀▀█████", "          ███▀▀▀▀██▄  ▀▀▀"),
    ("  ▄██ ▄▄     ██▄", "███▄▄███  ███    ███  ███"),
    ("████   ▀█▄    ████", "███▀▀     ████████▀   ███"),
    ("████  ▄█▀ ▄▄▄ ████", "███       ███         ███"),
    ("  ▀██        ██▀", "███       ███         ███"),
    ("  █████▄▄▄▄█████", ""),
    ("   ▀▀  ████  ▀▀", ""),
];

pub fn lockup(width: usize) -> Vec<String> {
    let colors = current_theme().colors;
    if width < WORD_WIDTH {
        let label = match width {
            0 => return Vec::new(),
            1..=3 => &"rPi"[..width],
            4..=6 => " rPi",
            _ => " >_ rPi",
        };
        return vec![colors.text.fg(label)];
    }

    LOGO.iter()
        .filter(|(_, word)| width >= COLS || !word.is_empty())
        .map(|(gear, word)| {
            let mut row = INSET.to_owned();
            if width >= COLS {
                row.push_str(&colors.accent.fg(&format!("{gear:GEAR_COLS$}")));
                row.push_str(GAP);
            }
            row.push_str(&colors.text.fg(&format!("{word:WORD_COLS$}")));
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_tui::ansi::{strip_ansi, visible_width};

    #[test]
    fn split_pane_keeps_the_complete_wordmark() {
        let full = lockup(COLS);
        let narrow = lockup(WORD_WIDTH);
        assert_eq!(full.len(), ROWS);
        assert_eq!(narrow.len(), 6);
        for (wide, word) in full.iter().zip(&narrow) {
            assert_eq!(visible_width(wide), COLS);
            assert_eq!(visible_width(word), WORD_WIDTH);
            assert!(strip_ansi(wide).ends_with(&strip_ansi(word)));
        }
    }

    #[test]
    fn logo_never_wraps_or_splits_a_glyph() {
        for width in 0..=COLS {
            let rows = lockup(width);
            assert!(rows.iter().all(|row| visible_width(row) <= width));
            if (3..WORD_WIDTH).contains(&width) {
                assert_eq!(rows.len(), 1);
                assert!(strip_ansi(&rows[0]).ends_with("rPi"));
            }
        }
    }
}
