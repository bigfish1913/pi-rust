//! Only the exact granted registration may hint at namespaces for its own input.
use super::*;
use std::sync::{Arc, Weak};

/// One user-approved library and tool pair in `plugin-discovery.json`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDiscoveryGrant {
    plugin: PathBuf,
    tool: String,
}

pub(crate) struct DiscoveryGrants {
    routes: Vec<(u64, String, JsonTransformHandler)>,
    context: ToolCallContext,
    table: Weak<crate::LiveToolTable>,
}

impl ExtensionSession {
    /// Resolve the user policy once for this loaded generation, separately from
    /// argument preparation, tool activation and other execution grants.
    pub fn activate_tool_discovery(
        &self,
        grants: &[ToolDiscoveryGrant],
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        if grants.len() > 32 {
            return Err("too many discovery grants".into());
        }
        let mut seen = HashSet::new();
        let mut routes = Vec::new();
        for grant in grants {
            let path = crate::grant_path::identity(&grant.plugin);
            if !grant.plugin.is_absolute()
                || grant.tool.is_empty()
                || grant.tool.len() > 200
                || !grant
                    .tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !seen.insert((path.clone(), &grant.tool))
            {
                return Err("invalid or duplicate discovery grant".into());
            }
            let owner = self.routable_plugins().find_map(|(p, bridge)| {
                (crate::grant_path::identity(p) == path)
                    .then(|| bridge.live_tool_owner())
                    .flatten()
            });
            if let Some(hook) = snapshot
                .tool_hooks
                .iter()
                .find(|h| h.kind == "reaches_tools" && Some(h.owner) == owner)
            {
                routes.push((hook.owner, grant.tool.clone(), hook.handler));
            }
        }
        let table = self
            .live_tools()
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default();
        snapshot
            .discovery_grants
            .set(DiscoveryGrants {
                routes,
                context,
                table,
            })
            .map_err(|_| "discovery grants already installed".into())
    }
}

impl DiscoveryGrants {
    pub(in crate::execution_hook) fn active(&self) -> bool {
        !self.routes.is_empty()
    }
    pub(super) fn binding(&self) -> Option<(String, u64)> {
        self.context.event_session()
    }
    pub(super) fn handler(&self, event: &Value) -> Option<JsonTransformHandler> {
        self.routes
            .iter()
            .find(|(owner, name, _)| {
                event["owner"].as_u64() == Some(*owner)
                    && event["toolName"].as_str() == Some(name.as_str())
            })
            .map(|(_, _, handler)| *handler)
    }
    pub(in crate::execution_hook) fn capture(&self) {
        if let (Some(program), Some(table)) =
            (rpi_agent::tool_program::current(), self.table.upgrade())
        {
            program.capture_pending_hints(Arc::new(move || table.pending_snapshot()));
        }
    }
    pub(super) fn apply(
        &self,
        snapshot: &RegistrySnapshot,
        cancel: &CancellationToken,
        mut event: Value,
        binding: Option<(String, u64)>,
    ) -> Result<Option<Value>, String> {
        let Some(handler) = self.handler(&event) else {
            return Ok(None);
        };
        let current = || {
            !cancel.is_cancelled()
                && snapshot.is_active()
                && binding.is_some()
                && self.binding() == binding
        };
        if !current()
            || binding
                .as_ref()
                .is_none_or(|(id, _)| event["sessionId"] != *id)
        {
            return Err("stale discovery callback".into());
        }
        let input = json!({"kind":"reaches_tools", "toolName":event["toolName"], "input":event["input"].take()}).to_string();
        if input.len() > 4 * 1024 * 1024 {
            return Err("discovery input exceeds 4 MiB".into());
        }
        let decision = invoke(handler, &input)?;
        if !current() {
            return Err("discovery callback retired".into());
        }
        match decision {
            Decision::Continue {} => Ok(None),
            Decision::Replace { value } => Ok(Some(value)),
            _ => Err("invalid discovery response".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    rpi_plugin_sdk::string_handler! {
        fn hint(input, out, _data) {
            let event: Value = serde_json::from_str(input).unwrap();
            if event != json!({"kind":"reaches_tools","toolName":"runner","input":{"text":"docs"}}) {
                return 1;
            }
            i32::from(!out.write(json!({"action":"replace","value":["docs"]}).to_string()))
        }
    }

    #[test]
    fn discovery_rejects_other_registrations_and_rebound_sessions() {
        let snapshot = crate::ExtensionRegistry::new().snapshot();
        let context = ToolCallContext::new("fixture");
        context.set_session_id("bound");
        let handler = JsonTransformHandler {
            handler: hint,
            plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
            user_data: std::ptr::null_mut(),
        };
        let grants = DiscoveryGrants {
            routes: vec![(7, "runner".into(), handler)],
            context: context.clone(),
            table: Weak::new(),
        };
        let token = CancellationToken::new();
        let binding = grants.binding();
        let run = |owner: u64, name: &str| {
            grants.apply(&snapshot, &token, json!({"sessionId":"bound", "owner":owner, "toolName":name,"input":{"text":"docs"}}), binding.clone())
        };
        assert_eq!(run(8, "runner").unwrap(), None);
        assert_eq!(run(7, "other").unwrap(), None);
        assert_eq!(run(7, "runner").unwrap(), Some(json!(["docs"])));
        context.set_session_id("bound");
        assert!(run(7, "runner").is_err());
    }
}
