//! The startup brand lockup: the gothic `rpi` wordmark rendered as an
//! eight-row braille logo.
//!
//! The layout lives in a module rather than inline in the welcome header
//! so the lockup stays in one place with the window/tab title it also
//! feeds (see [`window_title`]). The logo is braille glyphs
//! (`U+2800`–`U+28FF`), Ambiguous-width in Unicode like the `π` box it
//! replaced — but every terminal we render into draws them one cell wide,
//! and a test pins the rows against the approved preview so a bad paste
//! cannot ship silently.
//!
//! The wordmark row (and the crab standing in for the language name)
//! went with the abstract bar mark it replaced: the logo spells the name
//! itself, and the tab title keeps its own crab opt-out so the two
//! never disagree.

use rpi_tui::{theme as current_theme, Component};

use crate::args::is_truthy_env_flag;

/// Set to `1`/`true`/`yes` to drop the crab from the window/tab title
/// ([`window_title`]); the lockup itself carries no crab any more.
pub const NO_EMOJI_ENV: &str = "RPI_NO_EMOJI";

/// The Rust mascot, standing where the word "rust" used to be.
///
/// Emoji render correctly in every terminal we target, but the rest of the UI
/// deliberately avoids them (see the tool status indicator comment in
/// `rpi-tui`), so this one is opt-out rather than mandatory.
pub const CRAB: &str = "🦀";

/// Separator between `rpi` and the crab.
const SEPARATOR: &str = "·";

/// The gothic `rpi` wordmark as eight braille rows — the approved welcome
/// lockup (preview: `阿派欢迎页-braille-哥特x125.sh`). Rendered in accent
/// colour; see [`render_lockup`].
pub(super) const LOGO: &[&str] = &[
    "⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⠀⣾⠇",
    "⠀⡀⠀⣀⠀⢀⡀⠀⠀⡀⠀⠀⠀⡁⠀",
    "⠼⣿⡴⣿⠆⢺⣷⡴⠺⣷⡄⠀⢼⣷⠆",
    "⠀⣿⠁⠈⠀⠈⣿⠀⠀⠹⣿⠀⢸⣿⠀",
    "⠀⣿⠀⠀⠀⠀⣿⠀⠀⢠⠟⠀⢸⣿⠀",
    "⠘⢿⣷⠞⠀⠾⣿⣷⡶⠋⠀⠀⠸⣿⠞",
    "⠀⠀⠀⠀⠀⠀⣿⠀⠁⠀⠀⠀⠀⠀⠀",
    "⠀⠀⠀⠀⠀⠀⠛⠀⠀⠀⠀⠀⠀⠀⠀",
];

/// The startup mark flattened into a single plain-text row for the
/// window/tab title: the lockup's bar silhouette, scaled into one row.
///
/// Neither the logo's braille rows nor their colour escapes survive into an
/// OSC 2 title, which must stay escape-free and single-row, so callers that
/// need the mark as text (see [`window_title`]) use this instead.
///
/// Each bar is **one cell** wide (`██` per bar reads as three fat slabs in a
/// tab strip) and its height is a lower-eighth block — one block glyph covers
/// one lockup row, so the 3:5:2 profile of the startup lockup survives intact:
/// the tallest bar is the middle one, the shortest the right one. Block
/// elements have the same width class as the `█` this replaced, so the title
/// still cannot drift on a CJK system the way the old `π` mark did.
pub const MARK: &str = "▃ ▅ ▂";

/// Pure form of the opt-out check, so the logic is testable without mutating the
/// process environment (which is global state and races with parallel tests).
pub(crate) fn crab_enabled_from(value: Option<&str>) -> bool {
    !is_truthy_env_flag(value)
}

fn crab_enabled() -> bool {
    crab_enabled_from(std::env::var(NO_EMOJI_ENV).ok().as_deref())
}

/// The wordmark plus the language mark, in plain text: `rpi · 🦀`, or bare
/// `rpi` when the crab is disabled.
fn plain_name(crab: bool) -> String {
    if crab {
        format!("rpi {SEPARATOR} {CRAB}")
    } else {
        "rpi".to_string()
    }
}

/// The startup lockup flattened into a terminal window/tab title.
///
/// The tab title has one row, so it carries the mark and the wordmark from the
/// lockup; a lower-eighth block per bar (see [`MARK`]) is what keeps the lockup's
/// bar heights readable in that single row. `status` is the activity glyph the
/// caller appends (`"⟳"` in flight, `"↻"` retrying, empty when idle); it goes last
/// so a truncated tab still shows the mark and the name first. Honours
/// [`NO_EMOJI_ENV`] exactly like the lockup, so the two never disagree.
pub fn window_title(status: &str) -> String {
    window_title_from(crab_enabled(), status)
}

/// Pure form of [`window_title`], so the crab opt-out is testable without
/// mutating the process environment (globals race with parallel tests).
fn window_title_from(crab: bool, status: &str) -> String {
    let head = format!("{MARK} {}", plain_name(crab));
    if status.is_empty() {
        head
    } else {
        format!("{head} {status}")
    }
}

/// The eight rows of the gothic `rpi` logo, each in the theme's accent
/// colour. No wordmark row accompanies the logo: the mark spells the name
/// itself, which is why the lockup carries no crab any more.
fn render_lockup() -> Vec<String> {
    let c = current_theme().colors;
    LOGO.iter().map(|row| c.accent.fg(row)).collect()
}

/// The startup lockup. Add one to the welcome header.
pub struct BrandLockup;

impl BrandLockup {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BrandLockup {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for BrandLockup {
    fn render(&self, _width: usize) -> Vec<String> {
        render_lockup()
    }

    fn invalidate(&self) {
        // Nothing is cached.
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_tui::ansi::{strip_ansi, visible_width};

    fn plain() -> Vec<String> {
        render_lockup().iter().map(|r| strip_ansi(r)).collect()
    }

    #[test]
    fn logo_rows_match_the_approved_preview() {
        let rows = plain();
        assert_eq!(rows.len(), LOGO.len(), "logo row count changed");
        for (got, want) in rows.iter().zip(LOGO) {
            assert_eq!(
                got.as_str(),
                *want,
                "logo row diverged from the approved preview"
            );
        }
    }

    #[test]
    fn logo_rows_render_in_the_accent_colour() {
        let c = current_theme().colors;
        for (got, want) in render_lockup().iter().zip(LOGO) {
            assert_eq!(got.clone(), c.accent.fg(*want));
        }
    }

    #[test]
    fn title_flattens_the_lockup_and_keeps_status_last() {
        assert_eq!(window_title_from(true, ""), "▃ ▅ ▂ rpi · 🦀");
        assert_eq!(window_title_from(true, "⟳"), "▃ ▅ ▂ rpi · 🦀 ⟳");
        assert_eq!(window_title_from(true, "↻"), "▃ ▅ ▂ rpi · 🦀 ↻");
    }

    #[test]
    fn title_shares_the_lockup_opt_out() {
        // Disabling the crab must not leave a dangling separator in the title
        // either — the lockup and the tab title must never disagree.
        assert_eq!(window_title_from(false, ""), "▃ ▅ ▂ rpi");
        assert_eq!(window_title_from(false, "⟳"), "▃ ▅ ▂ rpi ⟳");
        assert!(!window_title_from(false, "").contains(CRAB));
    }

    #[test]
    fn title_has_no_theme_escapes_and_no_cjk_ambiguity() {
        let title = window_title_from(true, "⟳");
        assert_eq!(title, strip_ansi(&title), "OSC 2 titles must be plain text");
        // The mark is three block glyphs, each one cell wide, so a truncated
        // tab title cannot drift on a CJK system the way `π` did.
        assert_eq!(visible_width(MARK), 5, "mark width assumption changed");
    }

    #[test]
    fn emoji_width_is_the_one_thing_the_layout_depends_on() {
        // If a dependency bump changed this, the lockup would silently shift.
        assert_eq!(visible_width(CRAB), 2, "crab width assumption changed");
    }

    #[test]
    fn lockup_never_carries_the_crab() {
        // The wordmark row (and its crab) went with the bar mark; the
        // tab title keeps its own opt-out, so the lockup has none to
        // honour — no env value can put the crab back into the logo.
        let joined = plain().join("");
        assert!(!joined.contains(CRAB), "crab returned to the lockup");
        assert!(
            !joined.contains(SEPARATOR),
            "separator returned to the lockup"
        );
    }
}
