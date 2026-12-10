//! OSC 7501 root program status and capability reply handling.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub const QUERY: &str = "\x1b]7501;?\x1b\\";
pub const CLEAR: &str = "\x1b]7501;state=clear\x1b\\";
const REPLY_PREFIX: &[u8] = b"\x1b]7501;?";
const REPLY_WINDOW: Duration = Duration::from_millis(150);
const MAX_SEQUENCE: usize = 4096;
const MAX_MESSAGE_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgramState {
    #[default]
    Idle,
    Working,
    Blocked(BlockedKind),
    Done,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramStatus<'a> {
    pub state: ProgramState,
    pub app: Option<&'a str>,
    pub message: Option<&'a str>,
}

impl ProgramStatus<'_> {
    pub fn encode(&self) -> String {
        let state = match self.state {
            ProgramState::Idle => "idle",
            ProgramState::Working => "working",
            ProgramState::Blocked(_) => "blocked",
            ProgramState::Done => "done",
            ProgramState::Error => "error",
        };
        let mut report = format!("\x1b]7501;state={state}");
        if let Some(app) = self.app.filter(|app| {
            (1..=32).contains(&app.len())
                && app.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-')
                })
        }) {
            report.push_str(":app=");
            report.push_str(app);
        }
        if let ProgramState::Blocked(kind) = self.state {
            report.push_str(":kind=");
            report.push_str(match kind {
                BlockedKind::Permission => "permission",
                BlockedKind::Question => "question",
                BlockedKind::Auth => "auth",
            });
        }
        if let Some(message) = self.message {
            let message: String = message
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .scan(0, |bytes, ch| {
                    *bytes += ch.len_utf8();
                    (*bytes <= MAX_MESSAGE_BYTES).then_some(ch)
                })
                .collect();
            let message = message.trim();
            if !message.is_empty() {
                report.push_str(":msg=");
                report.push_str(&STANDARD.encode(message));
            }
        }
        report.push_str("\x1b\\");
        report
    }
}

/// Crossterm yields key events for OSC replies. Only a complete reply is
/// consumed. Ordinary input is drained before the next terminal read.
#[derive(Default)]
pub struct ReplyFilter {
    armed_at: Option<Instant>,
    held: VecDeque<Event>,
    ready: VecDeque<Event>,
    bytes: Vec<u8>,
}

impl ReplyFilter {
    pub fn armed(now: Instant) -> Self {
        Self {
            armed_at: Some(now),
            ..Self::default()
        }
    }

    pub fn pop_ready(&mut self, now: Instant) -> Option<Event> {
        self.expire(now);
        self.ready.pop_front()
    }

    /// Returns true when the terminal confirmed support. The caller should
    /// drain `pop_ready` before reading more input, including paste lookahead.
    pub fn feed(&mut self, event: Event, now: Instant) -> bool {
        self.expire(now);
        if self.armed_at.is_none() {
            self.ready.push_back(event);
            return false;
        }
        // Resize/focus notifications can arrive between bytes of a reply.
        if matches!(
            event,
            Event::Resize(..) | Event::FocusGained | Event::FocusLost
        ) {
            self.ready.push_back(event);
            return false;
        }
        let bytes = key_bytes(&event, self.bytes.starts_with(REPLY_PREFIX));
        self.held.push_back(event);
        if let Some(bytes) = bytes {
            self.bytes.extend(bytes.into_iter().flatten());
            if REPLY_PREFIX.starts_with(&self.bytes) {
                return false;
            }
            if let Some(body) = self.bytes.strip_prefix(REPLY_PREFIX) {
                if self.bytes.len() <= MAX_SEQUENCE {
                    let rest = body
                        .strip_suffix(b"\x1b\\")
                        .or_else(|| body.strip_suffix(b"\x07"));
                    if let Some(rest) = rest {
                        if rest.iter().all(u8::is_ascii_graphic) {
                            self.armed_at = None;
                            self.bytes.clear();
                            self.held.clear();
                            return true;
                        }
                    } else if body
                        .strip_suffix(b"\x1b")
                        .unwrap_or(body)
                        .iter()
                        .all(u8::is_ascii_graphic)
                    {
                        return false;
                    }
                }
            }
        }
        self.release();
        false
    }

    fn expire(&mut self, now: Instant) {
        if self
            .armed_at
            .is_some_and(|armed| now.saturating_duration_since(armed) >= REPLY_WINDOW)
        {
            self.armed_at = None;
            self.release();
        }
    }

    fn release(&mut self) {
        self.bytes.clear();
        self.ready.append(&mut self.held);
    }
}

fn key_bytes(event: &Event, in_reply: bool) -> Option<[Option<u8>; 2]> {
    let Event::Key(key) = event else { return None };
    if key.kind != KeyEventKind::Press {
        return None;
    }
    let mods = key.modifiers;
    match key.code {
        // Unix Crossterm decodes BEL as Ctrl+G. Only reinterpret it inside a reply.
        KeyCode::Char('g') if in_reply && mods == KeyModifiers::CONTROL => Some([Some(7), None]),
        KeyCode::Esc if mods.is_empty() => Some([Some(27), None]),
        KeyCode::Char(ch) if ch.is_ascii() && (mods - KeyModifiers::SHIFT).is_empty() => {
            Some([Some(ch as u8), None])
        }
        KeyCode::Char(ch) if ch.is_ascii() && mods - KeyModifiers::SHIFT == KeyModifiers::ALT => {
            Some([Some(27), Some(ch as u8)])
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn ordinary_keys_are_ready_without_another_read() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        let letter = key(KeyCode::Char('a'), KeyModifiers::NONE);
        assert!(!filter.feed(escape.clone(), now));
        assert!(!filter.feed(letter.clone(), now));
        assert_eq!(filter.pop_ready(now), Some(escape));
        assert_eq!(filter.pop_ready(now), Some(letter));
        assert_eq!(filter.pop_ready(now), None);
    }

    #[test]
    fn lone_escape_is_released_at_deadline_and_never_held_when_disabled() {
        let now = Instant::now();
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        let mut filter = ReplyFilter::armed(now);
        assert!(!filter.feed(escape.clone(), now));
        assert_eq!(filter.pop_ready(now), None);
        assert_eq!(filter.pop_ready(now + REPLY_WINDOW), Some(escape.clone()));
        let mut filter = ReplyFilter::default();
        assert!(!filter.feed(escape.clone(), now));
        assert_eq!(filter.pop_ready(now), Some(escape));
    }

    #[test]
    fn replies_are_consumed_with_st_or_crossterm_bel() {
        for ending in [
            key(KeyCode::Char('\\'), KeyModifiers::ALT),
            key(KeyCode::Char('g'), KeyModifiers::CONTROL),
        ] {
            let now = Instant::now();
            let mut filter = ReplyFilter::armed(now);
            assert!(!filter.feed(key(KeyCode::Char(']'), KeyModifiers::ALT), now));
            for ch in "7501;?:states=idle".chars() {
                assert!(!filter.feed(key(KeyCode::Char(ch), KeyModifiers::NONE), now));
            }
            assert!(filter.feed(ending, now));
            assert_eq!(filter.pop_ready(now), None);
        }
    }

    #[test]
    fn root_reports_encode_blocked_kind_and_sanitized_message() {
        let status = ProgramStatus {
            state: ProgramState::Blocked(BlockedKind::Question),
            app: Some("rpi"),
            message: Some("a\u{7}b"),
        };
        assert_eq!(
            status.encode(),
            "\x1b]7501;state=blocked:app=rpi:kind=question:msg=YSBi\x1b\\"
        );
        assert_eq!(CLEAR, "\x1b]7501;state=clear\x1b\\");
    }
}
