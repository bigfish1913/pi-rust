//! Exact registration and tool routes. Discovery and declaration grants use separate slots.
use super::*;
use std::sync::{Arc, Weak};

/// One user-approved library and tool pair in `plugin-discovery.json`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDiscoveryGrant {
    plugin: PathBuf,
    tool: String,
}

/// One independently approved library and tool pair in `plugin-loadout.json`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadoutGrant {
    plugin: PathBuf,
    tool: String,
}

pub(crate) struct ToolRoutes {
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
        let routes = self.resolve_tool_routes(
            snapshot,
            "reaches_tools",
            grants.iter().map(|g| (&g.plugin, &g.tool)),
            context,
        )?;
        snapshot
            .discovery_grants
            .set(routes)
            .map_err(|_| "discovery grants already installed".into())
    }

    /// Only a grant for this exact loaded library and tool can change declarations.
    pub fn activate_tool_loadout(
        &self,
        grants: &[LoadoutGrant],
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let routes = self.resolve_tool_routes(
            snapshot,
            "prepare_loadout",
            grants.iter().map(|g| (&g.plugin, &g.tool)),
            context,
        )?;
        snapshot
            .loadout_grants
            .set(routes)
            .map_err(|_| "loadout grants already installed".into())
    }

    fn resolve_tool_routes<'a>(
        &self,
        snapshot: &RegistrySnapshot,
        kind: &str,
        grants: impl ExactSizeIterator<Item = (&'a PathBuf, &'a String)>,
        context: ToolCallContext,
    ) -> Result<ToolRoutes, String> {
        if grants.len() > 32 {
            return Err(format!("too many {kind} grants"));
        }
        let mut seen = HashSet::new();
        let mut routes = Vec::new();
        for (plugin, tool) in grants {
            let path = crate::grant_path::identity(plugin);
            if !plugin.is_absolute()
                || tool.is_empty()
                || tool.len() > 200
                || !tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !seen.insert((path.clone(), tool))
            {
                return Err("invalid or duplicate tool grant".into());
            }
            let owner = self.routable_plugins().find_map(|(p, bridge)| {
                (crate::grant_path::identity(p) == path)
                    .then(|| bridge.live_tool_owner())
                    .flatten()
            });
            if let Some(hook) = snapshot
                .tool_hooks
                .iter()
                .find(|h| h.kind == kind && Some(h.owner) == owner)
            {
                routes.push((hook.owner, tool.clone(), hook.handler));
            }
        }
        let table = self
            .live_tools()
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default();
        Ok(ToolRoutes {
            routes,
            context,
            table,
        })
    }
}

impl ToolRoutes {
    pub(in crate::execution_hook) fn active(&self) -> bool {
        !self.routes.is_empty()
    }
    pub(super) fn binding(&self) -> Option<(String, u64)> {
        self.context.event_session()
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
        kind: &str,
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
            return Err("stale tool callback".into());
        }
        // Never forward internal control fields, session IDs or owner handles.
        let mut payload = json!({"kind":kind,"toolName":event["toolName"]});
        if kind == "prepare_loadout" {
            for key in ["registered", "declared", "callable"] {
                payload[key] = event[key].take();
            }
            if event["includePending"] == true {
                if let Some(table) = self.table.upgrade() {
                    let pending = table.pending_snapshot();
                    let mut counts = std::collections::HashMap::new();
                    for entry in &pending {
                        if entry.publication != rpi_agent::tool_program::Publication::Failed {
                            *counts.entry(&entry.namespace.name).or_insert(0) += 1;
                        }
                    }
                    payload["pendingNamespaces"] = Value::Array(
                        pending
                            .iter()
                            .filter(|e| {
                                e.publication == rpi_agent::tool_program::Publication::Connecting
                                    && counts.get(&e.namespace.name) == Some(&1)
                                    && !payload["callable"].as_array().is_some_and(|ts| {
                                        ts.iter()
                                            .any(|t| t["namespace"]["name"] == e.namespace.name)
                                    })
                            })
                            .map(|e| e.listing())
                            .collect(),
                    );
                }
            }
        } else {
            payload["input"] = event["input"].take();
        }
        let input = payload.to_string();
        if input.len() > 4 * 1024 * 1024 {
            return Err("tool callback input exceeds 4 MiB".into());
        }
        let decision = invoke(handler, &input)?;
        if !current() {
            return Err("tool callback retired".into());
        }
        match decision {
            Decision::Continue {} => Ok(None),
            Decision::Replace { value } => Ok(Some(value)),
            _ => Err("invalid tool callback response".into()),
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

    rpi_plugin_sdk::string_handler! {fn prepare(input,out,_data){
        let e: Value = serde_json::from_str(input).unwrap();
        if e != json!({"kind":"prepare_loadout","toolName":"one","declared":[],"registered":[],"callable":[]}) {return 1;}
        i32::from(!out.write(json!({"action":"replace","value":{"hiddenDeclarations":["one"]}}).to_string()))
    }}

    #[test]
    fn loadout_route_checks_owner_generation_and_removes_private_fields() {
        let context = ToolCallContext::new("fixture");
        context.set_session_id("session");
        let registry = crate::ExtensionRegistry::new();
        let snapshot = registry.snapshot();
        let handler = JsonTransformHandler {
            handler: prepare,
            plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
            user_data: std::ptr::null_mut(),
        };
        let grants = ToolRoutes {
            context: context.clone(),
            routes: vec![(7, "one".into(), handler)],
            table: Weak::new(),
        };
        let signal = CancellationToken::new();
        let binding = grants.binding();
        let call = |owner, name, id| {
            grants.apply(&snapshot,&signal,"prepare_loadout",json!({
            "sessionId":id,"owner":owner,"toolName":name,"includePending":false,"declared":[],"registered":[],"callable":[],"input":"private"
        }),binding.clone())
        };
        assert_eq!(
            call(7, "one", "session").unwrap().unwrap()["hiddenDeclarations"],
            json!(["one"])
        );
        assert_eq!(call(8, "one", "session").unwrap(), None);
        assert_eq!(call(7, "two", "session").unwrap(), None);
        assert!(call(7, "one", "other").is_err());
        context.set_session_id("session");
        assert!(call(7, "one", "session").is_err());
        registry.invalidate();
        assert!(grants
            .apply(
                &snapshot,
                &signal,
                "prepare_loadout",
                json!({"owner":7,"toolName":"one","sessionId":"session"}),
                grants.binding()
            )
            .is_err());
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
        let grants = ToolRoutes {
            routes: vec![(7, "runner".into(), handler)],
            context: context.clone(),
            table: Weak::new(),
        };
        let token = CancellationToken::new();
        let binding = grants.binding();
        let run = |owner: u64, name: &str| {
            grants.apply(&snapshot, &token, "reaches_tools", json!({"sessionId":"bound", "owner":owner, "toolName":name,"input":{"text":"docs"}}), binding.clone())
        };
        assert_eq!(run(8, "runner").unwrap(), None);
        assert_eq!(run(7, "other").unwrap(), None);
        assert_eq!(run(7, "runner").unwrap(), Some(json!(["docs"])));
        context.set_session_id("bound");
        assert!(run(7, "runner").is_err());
    }
}
