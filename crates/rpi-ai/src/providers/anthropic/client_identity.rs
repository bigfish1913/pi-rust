//! Client identity policy for OAuth-authenticated Anthropic requests.
//!
//! The generic Anthropic transport takes this policy as a parameter; provider
//! entry points choose which client identity (if any) a credential requires.
//! Client-specific identity prompts, betas, headers and tool naming implement
//! [`ClientIdentity`].

/// Identity applied to an OAuth-authenticated Anthropic request.
pub(crate) trait ClientIdentity: Send + Sync {
    /// Leading system block the client identity requires.
    fn identity_prompt(&self) -> &str;
    /// Anthropic beta flags that must accompany the credential.
    fn betas(&self) -> &'static [&'static str];
    /// `user-agent` value for requests carrying this identity.
    fn user_agent(&self) -> String;
    /// Additional identity headers.
    fn headers(&self) -> &'static [(&'static str, &'static str)];
    /// Wire tool name for a declared tool name.
    fn wire_tool_name(&self, name: &str) -> String;
}

/// Declared tool name for a wire name, matched case-insensitively against the
/// tools declared for the request.
pub(crate) fn declared_tool_name<'a>(wire: &str, declared: &'a [String]) -> Option<&'a str> {
    declared
        .iter()
        .find(|name| name.eq_ignore_ascii_case(wire))
        .map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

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
