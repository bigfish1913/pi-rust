//! Client identity policy for OAuth-authenticated Anthropic requests.
//!
//! The generic Anthropic transport takes this policy as a parameter; provider
//! entry points choose which client identity (if any) a credential requires.
//! Client-specific identity prompts, betas, headers and tool naming implement
//! [`ClientIdentity`]. The concrete Claude Code identity belongs to the
//! built-in `anthropic` provider; provider packages own their own catalogs,
//! login/refresh/revocation and client-specific policies.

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

/// Declared tool name for a wire name.
///
/// An exact declared name wins. Otherwise a case-insensitive or
/// identity-normalized match is accepted only when it resolves to exactly one
/// declared name; ambiguous wire names return `None` so callers keep the wire
/// name instead of dispatching to a different tool.
pub(crate) fn declared_tool_name<'a>(
    wire: &str,
    declared: &'a [String],
    identity: Option<&dyn ClientIdentity>,
) -> Option<&'a str> {
    if let Some(exact) = declared.iter().find(|name| name.as_str() == wire) {
        return Some(exact.as_str());
    }
    let mut matches = declared.iter().filter(|name| {
        name.eq_ignore_ascii_case(wire)
            || identity.is_some_and(|identity| identity.wire_tool_name(name) == wire)
    });
    let first = matches.next()?;
    matches
        .all(|name| name.as_str() == first.as_str())
        .then_some(first.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UpperIdentity;

    impl ClientIdentity for UpperIdentity {
        fn identity_prompt(&self) -> &str {
            "upper"
        }
        fn betas(&self) -> &'static [&'static str] {
            &[]
        }
        fn user_agent(&self) -> String {
            "upper/1".into()
        }
        fn headers(&self) -> &'static [(&'static str, &'static str)] {
            &[]
        }
        fn wire_tool_name(&self, name: &str) -> String {
            name.to_uppercase()
        }
    }

    #[test]
    fn declared_names_restore_case_insensitively() {
        let declared = ["read".to_string(), "customTool".to_string()];
        assert_eq!(declared_tool_name("Read", &declared, None), Some("read"));
        assert_eq!(
            declared_tool_name("CUSTOMTOOL", &declared, None),
            Some("customTool")
        );
        assert_eq!(declared_tool_name("Bash", &declared, None), None);
    }

    #[test]
    fn exact_match_wins_in_both_declaration_orders() {
        let forward = ["lookup".to_string(), "Lookup".to_string()];
        assert_eq!(declared_tool_name("Lookup", &forward, None), Some("Lookup"));
        let reverse = ["Lookup".to_string(), "lookup".to_string()];
        assert_eq!(declared_tool_name("Lookup", &reverse, None), Some("Lookup"));
    }

    #[test]
    fn ambiguous_case_insensitive_wire_name_is_not_restored() {
        for declared in [
            ["lookup".to_string(), "Lookup".to_string()],
            ["Lookup".to_string(), "lookup".to_string()],
        ] {
            assert_eq!(
                declared_tool_name("LOOKUP", &declared, None),
                None,
                "a wire name matching two declarations must not pick one"
            );
        }
    }

    #[test]
    fn identical_duplicate_declarations_are_not_ambiguous() {
        let declared = ["read".to_string(), "read".to_string()];
        assert_eq!(declared_tool_name("Read", &declared, None), Some("read"));
        let identity = crate::providers::anthropic::claude_code::identity();
        assert_eq!(
            declared_tool_name("Read", &declared, Some(identity.as_ref())),
            Some("read")
        );
    }

    #[test]
    fn claude_code_normalization_collision_is_ambiguous() {
        let identity = crate::providers::anthropic::claude_code::identity();
        for declared in [
            ["read".to_string(), "READ".to_string()],
            ["READ".to_string(), "read".to_string()],
        ] {
            assert_eq!(
                declared_tool_name("Read", &declared, Some(identity.as_ref())),
                None,
                "declared names that normalize to Read must not pick one"
            );
        }
    }

    #[test]
    fn normalization_collision_is_ambiguous_without_an_exact_match() {
        let identity = UpperIdentity;
        for declared in [
            ["tool".to_string(), "Tool".to_string()],
            ["Tool".to_string(), "tool".to_string()],
        ] {
            assert_eq!(
                declared_tool_name("TOOL", &declared, Some(&identity)),
                None,
                "two declarations normalized to TOOL must not pick one"
            );
        }
        let exact = ["Tool".to_string(), "tool".to_string()];
        assert_eq!(
            declared_tool_name("Tool", &exact, Some(&identity)),
            Some("Tool"),
            "an exact declared name wins over a normalization collision"
        );
    }
}
