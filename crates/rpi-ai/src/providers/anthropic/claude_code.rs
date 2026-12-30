//! Claude Code client identity for Anthropic OAuth tokens. Mirrors the OAuth
//! arms of `packages/ai/src/api/anthropic-messages.ts`.

/// Claude Code release reported in `user-agent` on OAuth requests.
pub(super) const VERSION: &str = "2.1.322";

/// Leading system block Anthropic requires on every OAuth request.
pub(super) const IDENTITY_PROMPT: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

/// Anthropic beta flags required alongside an OAuth token.
pub(super) const OAUTH_BETAS: [&str; 2] = ["claude-code-20250219", "oauth-2025-04-20"];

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

/// Wire tool name for an OAuth request: Claude Code casing when the declared
/// name matches one, otherwise the declared name unchanged.
pub(super) fn wire_tool_name(name: &str) -> String {
    TOOL_NAMES
        .iter()
        .find(|known| known.eq_ignore_ascii_case(name))
        .map(|known| (*known).to_string())
        .unwrap_or_else(|| name.to_string())
}

/// Declared tool name for a wire name, matched case-insensitively against the
/// tools declared for the request (upstream `fromClaudeCodeName`).
pub(super) fn declared_tool_name<'a>(wire: &str, declared: &'a [String]) -> Option<&'a str> {
    declared
        .iter()
        .find(|name| name.eq_ignore_ascii_case(wire))
        .map(String::as_str)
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
    fn declared_names_restore_case_insensitively() {
        let declared = ["read".to_string(), "customTool".to_string()];
        assert_eq!(declared_tool_name("Read", &declared), Some("read"));
        assert_eq!(
            declared_tool_name("CUSTOMTOOL", &declared),
            Some("customTool")
        );
        assert_eq!(declared_tool_name("Bash", &declared), None);
    }
}
