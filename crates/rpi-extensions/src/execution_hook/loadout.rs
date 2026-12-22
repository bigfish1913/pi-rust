//! Bind presentation changes to explicitly selected registrations and tool names.
use super::*;
use crate::{ExtensionSession, LiveToolTable, ToolCallContext};
use std::{collections::HashSet, path::PathBuf};
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadoutGrant {
    plugin: PathBuf,
    tool: String,
}
pub(crate) struct LoadoutGrants {
    routes: Vec<(u64, String, JsonTransformHandler)>,
    context: ToolCallContext,
    live: Option<Arc<LiveToolTable>>,
}
impl ExtensionSession {
    pub fn activate_tool_loadout(
        &self,
        grants: Vec<LoadoutGrant>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_tool_route("prepare_loadout", grants, context)
    }
    pub fn activate_tool_discovery(
        &self,
        grants: Vec<LoadoutGrant>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_tool_route("reaches_tools", grants, context)
    }
    fn activate_tool_route(
        &self,
        kind: &str,
        grants: Vec<LoadoutGrant>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        if grants.len() > 32 {
            return Err("too many tool loadout grants".into());
        }
        let mut seen = HashSet::new();
        let mut routes = Vec::new();
        for mut grant in grants {
            grant.plugin = crate::grant_path::identity(&grant.plugin);
            if !grant.plugin.is_absolute()
                || grant.tool.is_empty()
                || grant.tool.len() > 200
                || !seen.insert((grant.plugin.clone(), grant.tool.clone()))
            {
                return Err("invalid or duplicate tool loadout grant".into());
            }
            let Some(owner) = self.routable_plugins().find_map(|(path, bridge)| {
                (path == grant.plugin)
                    .then(|| bridge.live_tool_owner())
                    .flatten()
            }) else {
                continue;
            };
            if let Some(hook) = snapshot
                .tool_hooks
                .iter()
                .find(|h| h.kind == kind && h.owner == owner)
            {
                routes.push((owner, grant.tool, hook.handler));
            }
        }
        let slot = if kind == "reaches_tools" {
            &snapshot.discovery_grants
        } else {
            &snapshot.loadout_grants
        };
        slot.set(LoadoutGrants {
            routes,
            context,
            live: self.live_tools(),
        })
        .map_err(|_| "loadout policy already installed".into())
    }
}
impl LoadoutGrants {
    pub(super) fn active(&self) -> bool {
        !self.routes.is_empty()
    }
    pub(crate) fn permits(&self, owner: u64, name: &str) -> bool {
        self.routes
            .iter()
            .any(|(id, tool, _)| *id == owner && tool == name)
    }
    pub(super) fn handler(&self, event: &Value) -> Option<JsonTransformHandler> {
        self.routes
            .iter()
            .find(|(owner, name, _)| {
                event["owner"].as_u64() == Some(*owner)
                    && event["toolName"].as_str() == Some(name.as_str())
            })
            .map(|(_, _, h)| *h)
    }
    pub(super) fn bind_pending(&self) {
        if let (Some(program), Some(table)) =
            (rpi_agent::tool_program::current(), self.live.clone())
        {
            program.capture_pending_hints(Arc::new(move || table.pending_snapshot()));
        }
    }
    pub(super) fn binding(&self) -> Option<(String, u64)> {
        self.context.event_session()
    }
    pub(super) fn apply(
        &self,
        snapshot: &RegistrySnapshot,
        signal: &CancellationToken,
        mut event: Value,
        binding: Option<(String, u64)>,
    ) -> Result<Option<Value>, String> {
        let current = || {
            !signal.is_cancelled()
                && snapshot.is_active()
                && binding.is_some()
                && self.binding() == binding
        };
        if !current()
            || binding
                .as_ref()
                .is_none_or(|(id, _)| event["sessionId"] != *id)
        {
            return Err("stale loadout".into());
        }
        let Some(handler) = self.handler(&event) else {
            return Ok(None);
        };
        let fields = event.as_object_mut().ok_or("invalid loadout")?;
        fields.remove("owner");
        if fields.remove("includePending") == Some(Value::Bool(true)) {
            if let Some(table) = &self.live {
                let pending = table
                    .pending_snapshot()
                    .into_iter()
                    .filter(|e| {
                        e.publication == rpi_agent::tool_program::Publication::Connecting
                            && !event["callable"].as_array().is_some_and(|ts| {
                                ts.iter()
                                    .any(|t| t["namespace"]["name"] == e.namespace.name)
                            })
                    })
                    .map(|e| e.listing())
                    .collect();
                event["pendingNamespaces"] = Value::Array(pending);
            }
        }
        let input = event.to_string();
        if input.len() > 4 * 1024 * 1024 {
            return Err("loadout input exceeds 4 MiB".into());
        }
        let decision = invoke(handler, &input)?;
        if !current() {
            return Err("loadout retired".into());
        }
        match decision {
            Decision::Continue {} => Ok(None),
            Decision::Replace { value } => Ok(Some(value)),
            _ => Err("unsupported loadout response".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    rpi_plugin_sdk::string_handler! {fn prepare(input,out,_data){
        let value:Value=serde_json::from_str(input).unwrap();
        if value.get("owner").is_some() || value.get("includePending").is_some(){return 1;}
        i32::from(!out.write(json!({"action":"replace","value":{"hiddenDeclarations":["one"]}}).to_string()))
    }}
    #[test]
    fn matching_grant_is_bound_to_exact_owner_and_active_session() {
        let context = ToolCallContext::new("test");
        context.set_session_id("session");
        let handler = JsonTransformHandler {
            handler: prepare,
            plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
            user_data: std::ptr::null_mut(),
        };
        let grants = LoadoutGrants {
            context: context.clone(),
            routes: vec![(7, "one".into(), handler)],
            live: None,
        };
        let registry = crate::ExtensionRegistry::new();
        let snapshot = registry.snapshot();
        let signal = CancellationToken::new();
        let binding = grants.binding();
        let call = |owner, name| {
            grants.apply(
                &snapshot,
                &signal,
                json!({"owner":owner,"toolName":name,"sessionId":"session","includePending":true}),
                binding.clone(),
            )
        };
        assert_eq!(
            call(7, "one").unwrap().unwrap()["hiddenDeclarations"],
            json!(["one"])
        );
        assert_eq!(call(8, "one").unwrap(), None);
        assert_eq!(call(7, "two").unwrap(), None);
        context.set_session_id("session");
        assert!(call(7, "one").is_err());
        registry.invalidate();
        assert!(grants
            .apply(
                &snapshot,
                &signal,
                json!({"owner":7,"toolName":"one","sessionId":"session"}),
                grants.binding()
            )
            .is_err());
    }
}
