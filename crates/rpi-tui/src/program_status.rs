//! Program Status Protocol (OSC 7501, revision 0.4) support.
//!
//! rpi reports only two states: `working` while an agent run is active and
//! `idle` when it is not. Tool execution is part of the run from the terminal's
//! perspective. Two things live here:
//!
//! * [`ProgramStatus`], the report builder that owns the wire format.
//! * [`ReplyFilter`], which keeps the terminal's answer to the capability
//!   probe out of the editor.
//!
//! Nothing here decides *when* a report is sent; that is the caller's job.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

/// Maximum decoded bytes for a `title` value in revision 0.4.
pub const MAX_TITLE_BYTES: usize = 192;

/// Maximum complete sequence size, including the OSC introducer and terminator.
const MAX_SEQUENCE: usize = 4096;

/// How long [`ReplyFilter`] waits for the probe answer before it hands back
/// input it is holding. A terminal writes a reply in one burst, so this only
/// has to cover the gap between the probe and the reply arriving — and it is
/// the worst case delay a lone `Esc` can ever see.
pub const REPLY_WINDOW: Duration = Duration::from_millis(150);

/// The plain OSC introducer, before the reply body. crossterm reports it as
/// separate key events, so the filter rebuilds it byte by byte.
const INTRODUCER: &[u8] = b"\x1b]7501;";

const BEL: u8 = 0x07;
const ESC: u8 = 0x1b;
const ST_TAIL: u8 = b'\\';

/// The two run states rpi reports to the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgramState {
    /// At rest, waiting for the user's next instruction.
    #[default]
    Idle,
    /// Busy with an agent run, including its tool calls.
    Working,
}

/// One OSC 7501 report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramStatus<'a> {
    /// What the terminal should show.
    pub state: ProgramState,
    /// Application identity, repeated on every root update.
    pub app: Option<&'a str>,
    /// Record id, when the report addresses a child record.
    pub id: Option<&'a str>,
    /// Short single-line label.
    pub title: Option<&'a str>,
}

impl<'a> ProgramStatus<'a> {
    pub fn idle() -> Self {
        Self::default()
    }

    pub fn working() -> Self {
        Self {
            state: ProgramState::Working,
            ..Self::default()
        }
    }

    pub fn with_app(mut self, app: &'a str) -> Self {
        self.app = Some(app);
        self
    }

    pub fn with_id(mut self, id: &'a str) -> Self {
        self.id = Some(id);
        self
    }

    pub fn with_title(mut self, title: &'a str) -> Self {
        self.title = Some(title);
        self
    }

    /// Render the complete `OSC 7501 ; pairs ST` sequence.
    ///
    /// Returns an empty string when the encoded report cannot be represented;
    /// callers treat that as "send nothing".
    pub fn encode(&self) -> String {
        let action = match self.state {
            ProgramState::Idle => "idle",
            ProgramState::Working => "working",
        };
        let title = self
            .title
            .map(|text| sanitize_text(text, MAX_TITLE_BYTES))
            .filter(|text| !text.is_empty());

        if title
            .as_ref()
            .is_some_and(|text| text.len() > MAX_TITLE_BYTES)
        {
            return String::new();
        }

        let mut out = format!("\x1b]7501;state={action}");
        for (key, value) in [
            ("id", self.id.filter(|value| valid_identifier(value))),
            ("app", self.app.filter(|value| valid_app_id(value))),
        ] {
            if let Some(value) = value {
                out.push_str(&format!(":{key}={value}"));
            }
        }
        if let Some(title) = title {
            out.push_str(":title=");
            out.push_str(&BASE64.encode(title.as_bytes()));
        }
        out.push_str("\x1b\\");
        if out.len() > MAX_SEQUENCE {
            return String::new();
        }
        out
    }
}

/// The capability probe a host sends once at startup.
///
/// A terminal that understands OSC 7501 answers with the same bytes, so the
/// answer must be read through [`ReplyFilter`].
pub fn query() -> String {
    "\x1b]7501;?\x1b\\".to_string()
}

/// OSC 7501 identifiers are hierarchical segments of ASCII letters, digits,
/// `_`, `.`, `+`, or `-`.
fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.split('/').count() <= 8
        && value.split('/').all(|segment| {
            !segment.is_empty() && segment.len() <= 32 && segment.bytes().all(identifier_byte)
        })
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-')
}

fn valid_app_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 32 && value.bytes().all(identifier_byte)
}

/// Whether a complete OSC 7501 frame is a capability reply.
///
/// This is deliberately a subset of the protocol parser: rpi only needs to
/// recognize the answer to the one probe it sends.
fn is_capability_reply(frame: &[u8]) -> bool {
    let Some(body) = frame
        .strip_prefix(INTRODUCER)
        .and_then(|frame| frame.strip_suffix(b"\x1b\\"))
        .or_else(|| {
            frame
                .strip_prefix(INTRODUCER)
                .and_then(|frame| frame.strip_suffix(&[BEL]))
        })
    else {
        return false;
    };
    let Ok(body) = std::str::from_utf8(body) else {
        return false;
    };
    let payload = body.strip_prefix("7501;").unwrap_or(body);
    let Some(answer) = payload.strip_prefix('?') else {
        return false;
    };
    !answer.bytes().any(|byte| byte == BEL || byte == ESC)
}

/// Free text is a single line: runs of whitespace and control characters
/// collapse to one space, trailing space is dropped, and the result is cut on a
/// UTF-8 boundary at `max_bytes`.
fn sanitize_text(text: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_bytes));
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    if out.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        while out.ends_with(' ') {
            out.pop();
        }
    }
    out
}

/// What [`ReplyFilter::feed`] did with one input event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyFilterOutcome {
    /// A normal input event; route it to the editor.
    Event(Event),
    /// The terminal answered the capability probe.
    Reply,
    /// Nothing to route: bytes are being assembled, or a malformed frame was
    /// discarded. The caller keeps waiting for the next event.
    Hold,
}

/// Keeps a terminal's OSC 7501 answer from reaching the editor.
///
/// crossterm has no notion of a terminal reply: it reports the answer as
/// ordinary key events (`ESC ] 7501 ; ? ESC \` arrives as `Alt+]` followed by
/// the body characters and `Alt+\`). Holding that run until it is recognized
/// stops a probe from typing `]7501;?` into the prompt.
///
/// The filter is armed only for the probe window. Every event passes straight
/// through while it is disarmed, and it disarms itself as soon as the answer
/// arrives or [`ReplyFilter::flush_stale`] decides the terminal is not going to
/// answer — so typing never pays for the probe.
pub struct ReplyFilter {
    /// Events already matched into the current candidate frame, in order.
    held: Vec<Event>,
    /// Bytes of the candidate frame, rebuilt from `held`.
    bytes: Vec<u8>,
    /// Events released by a mismatch, awaiting their own `feed` return.
    pending: VecDeque<Event>,
    /// When the probe was sent; `None` once the filter stopped holding input.
    armed_at: Option<Instant>,
}

impl Default for ReplyFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplyFilter {
    /// A filter that is not armed and forwards every event untouched.
    pub fn new() -> Self {
        Self {
            held: Vec::new(),
            bytes: Vec::new(),
            pending: VecDeque::new(),
            armed_at: None,
        }
    }

    /// A filter armed for a probe written at `now`.
    pub fn armed(now: Instant) -> Self {
        let mut filter = Self::new();
        filter.arm(now);
        filter
    }

    /// Arm the filter for a probe written at `now`.
    pub fn arm(&mut self, now: Instant) {
        self.armed_at = Some(now);
    }

    /// Whether input can currently be held back waiting for a reply.
    pub fn is_armed(&self) -> bool {
        self.armed_at.is_some()
    }

    /// Hand one input event to the filter.
    pub fn feed(&mut self, event: Event) -> ReplyFilterOutcome {
        if let Some(next) = self.pending.pop_front() {
            self.pending.push_back(event);
            return ReplyFilterOutcome::Event(next);
        }
        if !self.is_armed() {
            return ReplyFilterOutcome::Event(event);
        }
        let Some(incoming) = key_bytes(&event) else {
            return ReplyFilterOutcome::Event(event);
        };
        if incoming.is_empty() {
            return ReplyFilterOutcome::Event(event);
        }
        // Only a frame that starts (or continues) with `ESC` can be part of a
        // reply; anything else is ordinary typing and must not be delayed.
        if self.held.is_empty() && incoming[0] != ESC {
            return ReplyFilterOutcome::Event(event);
        }

        self.held.push(event);
        self.bytes.extend_from_slice(&incoming);

        let overlap = self.bytes.len().min(INTRODUCER.len());
        if self.bytes[..overlap] != INTRODUCER[..overlap] {
            // Ordinary input that merely began with `ESC`, e.g. the user's own
            // Escape key. Hand it back and keep waiting for a real reply.
            return self.release();
        }
        if self.bytes.len() <= INTRODUCER.len() {
            return ReplyFilterOutcome::Hold;
        }

        if self.frame_complete() {
            let frame = std::mem::take(&mut self.bytes);
            self.held.clear();
            self.armed_at = None;
            // Any well-formed 7501 capability reply proves the terminal
            // speaks the protocol. Bytes that match the introducer but not the
            // grammar are dropped rather than replayed as keystrokes.
            if is_capability_reply(&frame) {
                return ReplyFilterOutcome::Reply;
            }
            return ReplyFilterOutcome::Hold;
        }

        if self.bytes.len() > MAX_SEQUENCE {
            self.bytes.clear();
            self.held.clear();
            self.armed_at = None;
            return ReplyFilterOutcome::Hold;
        }
        ReplyFilterOutcome::Hold
    }

    /// Release held input once the probe window has elapsed.
    ///
    /// Hosts call this on their input timeout. It bounds how long a keypress —
    /// in practice a lone `Esc` — can be held while a terminal that will never
    /// answer stays silent.
    pub fn flush_stale(&mut self, now: Instant) -> Option<Event> {
        let armed_at = self.armed_at?;
        if now.duration_since(armed_at) < REPLY_WINDOW {
            return None;
        }
        self.armed_at = None;
        self.bytes.clear();
        let mut held = std::mem::take(&mut self.held).into_iter();
        let first = held.next();
        self.pending.extend(held);
        first
    }

    /// Whether a reply body terminator (BEL or `ESC \`) has arrived.
    fn frame_complete(&self) -> bool {
        let body = &self.bytes[INTRODUCER.len()..];
        body.iter().enumerate().any(|(index, byte)| {
            *byte == BEL || (*byte == ESC && body.get(index + 1) == Some(&ST_TAIL))
        })
    }

    fn release(&mut self) -> ReplyFilterOutcome {
        self.bytes.clear();
        let mut held = std::mem::take(&mut self.held).into_iter();
        let first = held.next();
        self.pending.extend(held);
        match first {
            Some(event) => ReplyFilterOutcome::Event(event),
            None => ReplyFilterOutcome::Hold,
        }
    }
}

/// Rebuild the bytes a terminal sent for one crossterm event, or `None` when
/// the event cannot be part of a reply.
fn key_bytes(event: &Event) -> Option<Vec<u8>> {
    let Event::Key(key) = event else {
        return None;
    };
    if key.kind != KeyEventKind::Press || key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    Some(match key.code {
        KeyCode::Esc if key.modifiers.is_empty() => vec![ESC],
        // crossterm folds an unknown `ESC x` pair into Alt+`x`, which is how it
        // reports both the introducer's `ESC ]` and the closing `ESC \`.
        KeyCode::Char(ch) if key.modifiers.contains(KeyModifiers::ALT) && ch.is_ascii() => {
            vec![ESC, ch as u8]
        }
        KeyCode::Char(ch) if key.modifiers.is_empty() && ch.is_ascii() => vec![ch as u8],
        _ => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    use super::{query, ProgramStatus, ReplyFilter, ReplyFilterOutcome};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    /// The events crossterm produces for a terminal's probe answer:
    /// `ESC ] 7501 ; ? ESC \\` split into an introducer, body, and ST.
    fn reply_events(body: &str) -> Vec<Event> {
        let mut events = vec![key(KeyCode::Char(']'), KeyModifiers::ALT)];
        events.extend(
            body.chars()
                .map(|ch| key(KeyCode::Char(ch), KeyModifiers::NONE)),
        );
        events.push(key(KeyCode::Char('\\'), KeyModifiers::ALT));
        events
    }

    /// Feed every event and return the outcomes.
    fn feed_all(filter: &mut ReplyFilter, events: Vec<Event>) -> Vec<ReplyFilterOutcome> {
        events.into_iter().map(|event| filter.feed(event)).collect()
    }

    #[test]
    fn two_state_reports_use_the_spec_wire_format() {
        assert_eq!(
            ProgramStatus::working().with_app("rpi").encode(),
            "\x1b]7501;state=working:app=rpi\x1b\\"
        );
        assert_eq!(
            ProgramStatus::idle().with_app("rpi").encode(),
            "\x1b]7501;state=idle:app=rpi\x1b\\"
        );
    }

    #[test]
    fn invalid_app_identifiers_are_omitted() {
        let encoded = ProgramStatus::working()
            .with_app("not a valid app")
            .encode();

        assert!(!encoded.contains("app="));
        assert!(encoded.starts_with("\x1b]7501;state=working"));
    }

    #[test]
    fn query_is_the_bare_capability_probe() {
        assert_eq!(query(), "\x1b]7501;?\x1b\\");
    }

    #[test]
    fn reply_filter_swallows_the_capability_reply() {
        let now = std::time::Instant::now();
        let mut filter = ReplyFilter::armed(now);

        let outcomes = feed_all(&mut filter, reply_events("7501;?"));

        assert!(outcomes[..outcomes.len() - 1]
            .iter()
            .all(|outcome| *outcome == ReplyFilterOutcome::Hold));
        assert_eq!(outcomes.last(), Some(&ReplyFilterOutcome::Reply));
        assert!(!filter.is_armed());
    }

    #[test]
    fn capability_reply_with_extra_pairs_is_recognized() {
        let now = std::time::Instant::now();
        let mut filter = ReplyFilter::armed(now);

        let outcomes = feed_all(&mut filter, reply_events("7501;?:states=idle:kinds=auth"));

        assert_eq!(outcomes.last(), Some(&ReplyFilterOutcome::Reply));
        assert!(!filter.is_armed());
    }

    #[test]
    fn disarmed_filter_never_holds_input() {
        let mut filter = ReplyFilter::new();
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);

        assert_eq!(
            filter.feed(escape.clone()),
            ReplyFilterOutcome::Event(escape)
        );
    }

    #[test]
    fn lone_escape_is_released_after_the_probe_window() {
        let now = std::time::Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);

        assert_eq!(filter.feed(escape.clone()), ReplyFilterOutcome::Hold);
        assert_eq!(
            filter.flush_stale(now + std::time::Duration::from_millis(20)),
            None
        );
        assert_eq!(
            filter.flush_stale(now + super::REPLY_WINDOW),
            Some(escape),
            "a silent terminal must not hold Escape hostage"
        );
        assert!(!filter.is_armed());
    }

    #[test]
    fn escape_then_typing_returns_both_events_in_order() {
        let now = std::time::Instant::now();
        let mut filter = ReplyFilter::armed(now);
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        let letter = key(KeyCode::Char('a'), KeyModifiers::NONE);

        assert_eq!(filter.feed(escape.clone()), ReplyFilterOutcome::Hold);
        assert_eq!(
            filter.feed(letter.clone()),
            ReplyFilterOutcome::Event(escape)
        );
        assert_eq!(
            filter.feed(letter.clone()),
            ReplyFilterOutcome::Event(letter)
        );
    }

    #[test]
    fn malformed_frame_is_discarded_instead_of_typed() {
        let now = std::time::Instant::now();
        let mut filter = ReplyFilter::armed(now);

        // Matched the introducer, then junk, then BEL: framing is right but the
        // body is not the protocol. Nothing may reach the editor.
        let mut events = vec![key(KeyCode::Char(']'), KeyModifiers::ALT)];
        events.extend(
            "7501;!!!"
                .chars()
                .map(|ch| key(KeyCode::Char(ch), KeyModifiers::NONE)),
        );
        assert!(feed_all(&mut filter, events)
            .iter()
            .all(|outcome| *outcome == ReplyFilterOutcome::Hold));

        assert_eq!(
            filter.feed(key(KeyCode::Char('\u{7}'), KeyModifiers::NONE)),
            ReplyFilterOutcome::Hold
        );
        assert!(!filter.is_armed());

        // Nothing was replayed as a keystroke.
        let letter = key(KeyCode::Char('b'), KeyModifiers::NONE);
        assert_eq!(
            filter.feed(letter.clone()),
            ReplyFilterOutcome::Event(letter)
        );
    }

    #[test]
    fn complete_frame_with_bel_terminator_is_answered() {
        let now = std::time::Instant::now();
        let mut filter = ReplyFilter::armed(now);

        // `ESC ] 7501 ; ?` is held while the frame is open ...
        let mut open = reply_events("7501;?");
        let closing = open.pop().expect("ST event");
        assert!(feed_all(&mut filter, open)
            .iter()
            .all(|outcome| *outcome == ReplyFilterOutcome::Hold));
        assert!(filter.is_armed());

        // ... and BEL closes it just like the `ESC \` that was dropped above.
        assert_eq!(
            filter.feed(key(KeyCode::Char('\u{7}'), KeyModifiers::NONE)),
            ReplyFilterOutcome::Reply
        );
        assert!(!filter.is_armed());
        // The dropped ST is ordinary input now that the filter is disarmed.
        assert!(matches!(filter.feed(closing), ReplyFilterOutcome::Event(_)));
    }
}
