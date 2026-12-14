//! OSC 7501 root program status and capability reply handling.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

pub const QUERY: &str = "\x1b]7501;?\x1b\\";
pub const CLEAR: &str = "\x1b]7501;state=clear\x1b\\";
const REPLY_PREFIX: &[u8] = b"\x1b]7501;?";
// Some console input paths deliver the printable characters but lose one or
// both ESCs. Without framing, only accept the exact advertised capabilities.
const CONSOLE_REPLY: &[u8] =
    b"]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";
// Allow a late first byte without holding an ambiguous Esc for the entire probe.
const PROBE_WINDOW: Duration = Duration::from_secs(5);
const PREFIX_IDLE: Duration = Duration::from_millis(150);
const REPLY_IDLE: Duration = Duration::from_secs(1);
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
    last_byte_at: Option<Instant>,
    terminator_release: Option<KeyCode>,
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
        // The terminator press disarms the filter. Its matching console
        // release can still follow, before the next real key.
        if let Some(code) = self.terminator_release.take() {
            if matches!(&event, Event::Key(up) if up.kind == KeyEventKind::Release && up.code == code)
            {
                return false;
            }
        }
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
        // A Windows console may report a key-up for each reply byte. Keep
        // matching pairs together so a failed match replays both in order.
        // At most one release can be held per press. Unrelated releases pass
        // through without interrupting a response or extending its deadline.
        if let Event::Key(up) = &event {
            if up.kind == KeyEventKind::Release {
                if matches!(self.held.back(), Some(Event::Key(down))
                    if down.kind == KeyEventKind::Press && down.code == up.code)
                {
                    self.held.push_back(event);
                } else {
                    self.ready.push_back(event);
                }
                return false;
            }
        }
        let in_reply = self.in_reply();
        let bytes = key_bytes(&event, in_reply);
        // A second Esc can start a split OSC after a user's Esc or a
        // truncated prefix. Inside the body it can instead start the ST.
        let starts_osc = match bytes {
            Some([Some(27), Some(b']')]) => true,
            Some([Some(27), None]) => !in_reply,
            _ => false,
        };
        if starts_osc && !self.bytes.is_empty() {
            self.release();
        }
        self.held.push_back(event);
        if let Some(bytes) = bytes {
            self.last_byte_at = Some(now);
            self.bytes.extend(bytes.into_iter().flatten());
            match classify_reply(&self.bytes) {
                ReplyMatch::Pending => return false,
                ReplyMatch::Complete => {
                    if let Some(Event::Key(down)) = self.held.back() {
                        self.terminator_release = Some(down.code);
                    }
                    self.armed_at = None;
                    self.last_byte_at = None;
                    self.bytes.clear();
                    self.held.clear();
                    return true;
                }
                ReplyMatch::Mismatch => {}
            }
        }
        self.release();
        false
    }

    fn in_reply(&self) -> bool {
        self.bytes.starts_with(REPLY_PREFIX) || self.bytes.starts_with(&REPLY_PREFIX[1..])
    }

    fn expire(&mut self, now: Instant) {
        // Once the OSC number and query marker are known, allow a pause
        // between console reads without delaying an ordinary Escape key.
        let idle = if self.in_reply() {
            REPLY_IDLE
        } else {
            PREFIX_IDLE
        };
        if self
            .last_byte_at
            .is_some_and(|last| now.saturating_duration_since(last) >= idle)
        {
            self.release();
        }
        // A response that has already started may finish across the deadline.
        if self.held.is_empty()
            && self
                .armed_at
                .is_some_and(|start| now.saturating_duration_since(start) >= PROBE_WINDOW)
        {
            self.armed_at = None;
        }
    }

    fn release(&mut self) {
        self.last_byte_at = None;
        self.bytes.clear();
        self.ready.append(&mut self.held);
    }
}

enum ReplyMatch {
    Pending,
    Complete,
    Mismatch,
}

fn classify_reply(bytes: &[u8]) -> ReplyMatch {
    if bytes.len() > MAX_SEQUENCE {
        return ReplyMatch::Mismatch;
    }
    let text = bytes.strip_prefix(b"\x1b").unwrap_or(bytes);
    if CONSOLE_REPLY.starts_with(text) {
        return ReplyMatch::Pending;
    }
    match text.strip_prefix(CONSOLE_REPLY) {
        Some(b"\x1b") => return ReplyMatch::Pending,
        Some(b"\\" | b"\x1b\\" | b"\x07") => return ReplyMatch::Complete,
        _ => {}
    }
    // All other replies require normal OSC framing, including the ESC in ST.
    let Some(body) = bytes.strip_prefix(REPLY_PREFIX) else {
        return ReplyMatch::Mismatch;
    };
    let rest = body
        .strip_suffix(b"\x1b\\")
        .or_else(|| body.strip_suffix(b"\x07"));
    if let Some(rest) = rest {
        if rest.iter().all(u8::is_ascii_graphic) {
            return ReplyMatch::Complete;
        }
    } else if body
        .strip_suffix(b"\x1b")
        .unwrap_or(body)
        .iter()
        .all(u8::is_ascii_graphic)
    {
        return ReplyMatch::Pending;
    }
    ReplyMatch::Mismatch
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
        assert_eq!(filter.pop_ready(now + PREFIX_IDLE), Some(escape.clone()));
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

    fn release_of(event: &Event) -> Event {
        let Event::Key(mut key) = event.clone() else {
            unreachable!()
        };
        key.kind = KeyEventKind::Release;
        Event::Key(key)
    }

    const CAPABILITIES: &str =
        "]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";

    #[test]
    fn console_reply_can_lose_either_or_both_escape_characters() {
        for (start, end) in [("", ""), ("", "\x1b"), ("\x1b", ""), ("\x1b", "\x1b")] {
            let now = Instant::now();
            let mut filter = ReplyFilter::armed(now);
            for ch in format!("{start}{CAPABILITIES}{end}\\").chars() {
                let code = if ch == '\x1b' {
                    KeyCode::Esc
                } else {
                    KeyCode::Char(ch)
                };
                let down = key(code, KeyModifiers::NONE);
                let up = release_of(&down);
                assert_eq!(filter.feed(down, now), ch == '\\');
                assert_eq!(filter.pop_ready(now), None);
                assert!(!filter.feed(up, now));
                assert_eq!(filter.pop_ready(now), None);
            }
            let next = key(KeyCode::Char('a'), KeyModifiers::NONE);
            assert!(!filter.feed(next.clone(), now));
            assert_eq!(filter.pop_ready(now), Some(next));
        }
    }

    #[test]
    fn recognized_reply_survives_a_pause_between_chunks() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        for ch in CAPABILITIES[..26].chars() {
            let mods = if ch == ']' {
                KeyModifiers::ALT
            } else {
                KeyModifiers::NONE
            };
            assert!(!filter.feed(key(KeyCode::Char(ch), mods), now));
        }
        let later = now + Duration::from_millis(250);
        assert_eq!(filter.pop_ready(later), None);
        for ch in CAPABILITIES[26..].chars() {
            assert!(!filter.feed(key(KeyCode::Char(ch), KeyModifiers::NONE), later));
        }
        assert!(filter.feed(key(KeyCode::Char('\\'), KeyModifiers::ALT), later));
        assert_eq!(filter.pop_ready(later), None);
    }

    #[test]
    fn printable_reply_lookalikes_and_paste_are_preserved() {
        let now = Instant::now();
        let literal = format!("{CAPABILITIES}\\");
        for (text, at) in [
            ("]7501;?\\", now),
            ("]7501;?:states=idle\\", now),
            (literal.as_str(), now + PROBE_WINDOW),
        ] {
            let mut filter = ReplyFilter::armed(now);
            let events: Vec<_> = text
                .chars()
                .map(|ch| key(KeyCode::Char(ch), KeyModifiers::NONE))
                .collect();
            for event in &events {
                assert!(!filter.feed(event.clone(), at));
            }
            for event in events {
                assert_eq!(filter.pop_ready(at), Some(event));
            }
            assert_eq!(filter.pop_ready(at), None);
        }
        let mut filter = ReplyFilter::armed(now);
        let paste = Event::Paste(literal);
        assert!(!filter.feed(paste.clone(), now));
        assert_eq!(filter.pop_ready(now), Some(paste));
    }

    #[test]
    fn truncated_console_reply_replays_at_idle_deadline() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let text = "]7501;?:states=idle";
        for ch in text.chars() {
            assert!(!filter.feed(key(KeyCode::Char(ch), KeyModifiers::NONE), now));
        }
        assert_eq!(filter.pop_ready(now + PREFIX_IDLE), None);
        for ch in text.chars() {
            assert_eq!(
                filter.pop_ready(now + REPLY_IDLE),
                Some(key(KeyCode::Char(ch), KeyModifiers::NONE))
            );
        }
        assert_eq!(filter.pop_ready(now + REPLY_IDLE), None);
    }

    #[test]
    fn late_capability_reply_survives_polling_and_key_releases() {
        let start = Instant::now();
        let mut filter = ReplyFilter::armed(start);
        let now = start + Duration::from_millis(400);
        assert_eq!(filter.pop_ready(now), None);
        let prefix = key(KeyCode::Char(']'), KeyModifiers::ALT);
        let body = "7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";
        for event in std::iter::once(prefix).chain(
            body.chars()
                .map(|ch| key(KeyCode::Char(ch), KeyModifiers::NONE)),
        ) {
            let up = release_of(&event);
            assert!(!filter.feed(event, now));
            assert!(!filter.feed(up, now));
            assert_eq!(filter.pop_ready(now), None);
        }
        assert!(filter.feed(key(KeyCode::Char('\\'), KeyModifiers::ALT), now));
        assert_eq!(filter.pop_ready(now), None);
        let esc = key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!filter.feed(esc.clone(), now));
        assert_eq!(filter.pop_ready(now), Some(esc));
    }

    #[test]
    fn split_escape_reply_can_cross_the_original_probe_deadline() {
        let start = Instant::now();
        let mut filter = ReplyFilter::armed(start);
        let before = start + Duration::from_millis(149);
        let after = before + Duration::from_millis(4);
        assert!(!filter.feed(key(KeyCode::Esc, KeyModifiers::NONE), before));
        for ch in "]7501;?:states=idle".chars() {
            assert!(!filter.feed(key(KeyCode::Char(ch), KeyModifiers::NONE), after));
        }
        assert!(filter.feed(key(KeyCode::Char('g'), KeyModifiers::CONTROL), after));
        assert_eq!(filter.pop_ready(after), None);
    }

    #[test]
    fn split_osc_after_user_escape_replays_only_the_user_key_pair() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let esc = key(KeyCode::Esc, KeyModifiers::NONE);
        let up = release_of(&esc);
        for event in [esc.clone(), up.clone(), esc.clone(), up.clone()] {
            assert!(!filter.feed(event, now));
        }
        assert_eq!(filter.pop_ready(now), Some(esc.clone()));
        assert_eq!(filter.pop_ready(now), Some(up));
        for ch in "]7501;?:states=idle".chars() {
            assert!(!filter.feed(key(KeyCode::Char(ch), KeyModifiers::NONE), now));
        }
        assert!(!filter.feed(esc, now));
        assert!(filter.feed(key(KeyCode::Char('\\'), KeyModifiers::NONE), now));
        assert_eq!(filter.pop_ready(now), None);
    }

    #[test]
    fn incomplete_candidate_restores_keys_and_paste_in_order() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let alt = key(KeyCode::Char(']'), KeyModifiers::ALT);
        let events = [
            alt.clone(),
            release_of(&alt),
            key(KeyCode::Char('7'), KeyModifiers::NONE),
            Event::Paste("\x1b]7501;?:states=idle\x07".into()),
        ];
        for event in &events {
            assert!(!filter.feed(event.clone(), now));
        }
        for event in events {
            assert_eq!(filter.pop_ready(now), Some(event));
        }
        assert_eq!(filter.pop_ready(now), None);
    }

    #[test]
    fn late_escape_times_out_and_probe_does_not_delay_future_keys() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let esc = key(KeyCode::Esc, KeyModifiers::NONE);
        let late = now + Duration::from_millis(400);
        filter.feed(esc.clone(), late);
        assert_eq!(filter.pop_ready(late + PREFIX_IDLE), Some(esc.clone()));
        filter.feed(esc.clone(), now + PROBE_WINDOW);
        assert_eq!(filter.pop_ready(now + PROBE_WINDOW), Some(esc));
    }

    #[test]
    fn prior_escape_is_preserved_when_a_reply_arrives_near_timeout() {
        let now = Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let esc = key(KeyCode::Esc, KeyModifiers::NONE);
        let start = now + PROBE_WINDOW - Duration::from_millis(1);
        filter.feed(esc.clone(), start);
        filter.feed(key(KeyCode::Char(']'), KeyModifiers::ALT), start);
        assert_eq!(filter.pop_ready(start), Some(esc));
        let end = now + PROBE_WINDOW;
        for ch in "7501;?:states=idle".chars() {
            assert!(!filter.feed(key(KeyCode::Char(ch), KeyModifiers::NONE), end));
        }
        assert!(filter.feed(key(KeyCode::Char('\\'), KeyModifiers::ALT), end));
        assert_eq!(filter.pop_ready(end), None);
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
