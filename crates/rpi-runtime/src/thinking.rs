//! Shared thinking-level parsing.
use rpi_ai::ThinkingLevel;
pub const VALID_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
pub fn parse_thinking_level(s: &str) -> Option<ThinkingLevel> {
    ThinkingLevel::parse(s)
}
