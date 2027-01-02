//! Claude Code client identity for Anthropic OAuth tokens. Mirrors the OAuth
//! arms of `packages/ai/src/api/anthropic-messages.ts`.
//!
//! The concrete Claude Code identity is owned by the built-in `anthropic`
//! provider in `rpi-ai`; provider packages own their own catalogs,
//! login/refresh/revocation and client identities.

use super::client_identity::ClientIdentity;
use std::sync::Arc;

/// Claude Code release reported in `user-agent` on OAuth requests.
pub(super) const VERSION: &str = "2.1.322";

/// Leading system block Anthropic requires on every OAuth request.
pub(super) const IDENTITY_PROMPT: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

/// Anthropic beta flags required alongside an OAuth token.
const OAUTH_BETAS: [&str; 2] = ["claude-code-20250219", "oauth-2025-04-20"];

/// Claude Code 2.x tool names in their canonical casing.
const TOOL_NAMES: [&str; 17] = [
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

/// OAuth access tokens carry this marker (upstream `isOAuthToken`).
pub(super) fn is_oauth_token(token: &str) -> bool {
    token.contains("sk-ant-oat")
}

/// The Claude Code client identity applied to `sk-ant-oat*` credentials.
struct ClaudeCodeIdentity;

impl ClientIdentity for ClaudeCodeIdentity {
    fn identity_prompt(&self) -> &str {
        IDENTITY_PROMPT
    }

    fn betas(&self) -> &'static [&'static str] {
        &OAUTH_BETAS
    }

    fn user_agent(&self) -> String {
        format!("claude-cli/{VERSION}")
    }

    fn headers(&self) -> &'static [(&'static str, &'static str)] {
        &[("x-app", "cli")]
    }

    fn wire_tool_name(&self, name: &str) -> String {
        wire_tool_name(name)
    }
}

/// Shared Claude Code identity for OAuth requests.
pub(super) fn identity() -> Arc<dyn ClientIdentity> {
    Arc::new(ClaudeCodeIdentity)
}

/// Wire tool name for an OAuth request: Claude Code casing when the declared
/// name matches one, otherwise the declared name unchanged.
fn wire_tool_name(name: &str) -> String {
    TOOL_NAMES
        .iter()
        .find(|known| known.eq_ignore_ascii_case(name))
        .map(|known| (*known).to_string())
        .unwrap_or_else(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_tokens_are_recognized_by_marker() {
        assert!(is_oauth_token("sk-ant-oat01-abc"));
        assert!(is_oauth_token("wrapped-sk-ant-oat-token"));
        assert!(!is_oauth_token("sk-ant-api03-plain-key"));
        assert!(!is_oauth_token(""));
    }

    #[test]
    fn wire_names_use_claude_code_casing_when_known() {
        assert_eq!(wire_tool_name("read"), "Read");
        assert_eq!(wire_tool_name("BASH"), "Bash");
        assert_eq!(wire_tool_name("TodoWrite"), "TodoWrite");
        assert_eq!(wire_tool_name("todo_write"), "todo_write");
        assert_eq!(wire_tool_name("MyTool"), "MyTool");
    }

    #[test]
    fn claude_code_identity_exposes_prompt_betas_and_headers() {
        let identity = identity();
        assert_eq!(identity.identity_prompt(), IDENTITY_PROMPT);
        assert_eq!(identity.betas(), &OAUTH_BETAS);
        assert_eq!(identity.user_agent(), format!("claude-cli/{VERSION}"));
        assert_eq!(identity.headers(), &[("x-app", "cli")]);
        assert_eq!(identity.wire_tool_name("read"), "Read");
    }
}
