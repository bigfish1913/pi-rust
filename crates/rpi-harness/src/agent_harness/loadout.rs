//! Project only the provider request. Live selection and execution bindings stay intact.
use super::*;
use rpi_ai::types::Tool;
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Changes {
    descriptions: BTreeMap<String, String>,
    hidden_declarations: Vec<String>,
}

impl Changes {
    fn accept(&mut self, value: Value, declared: &HashSet<&str>) {
        let Ok(patch) = serde_json::from_value::<Self>(value) else {
            return;
        };
        if patch.descriptions.iter().any(|(name, text)| {
            !declared.contains(name.as_str()) || text.len() > 8192 || text.trim().is_empty()
        }) || patch
            .hidden_declarations
            .iter()
            .any(|name| !declared.contains(name.as_str()))
        {
            return;
        }
        self.descriptions.extend(patch.descriptions);
        self.hidden_declarations.extend(patch.hidden_declarations);
    }
}

fn entry(tool: &dyn AgentTool) -> Value {
    let mut value = rpi_agent::agent_tool::catalog_entry(tool);
    value["exposure"] = json!(tool.exposure());
    value["promptGuidelines"] = json!(tool.prompt_guidelines());
    value
}

impl AgentHarness {
    pub(crate) async fn prepare_loadout(
        &self,
        tools: &[Arc<dyn AgentTool>],
        declarations: &mut Vec<Tool>,
        hooks: &Arc<dyn rpi_ai::ProviderHooks>,
        signal: &CancellationToken,
    ) {
        if self.is_child || self.has_exact_resources() || signal.is_cancelled() {
            return;
        }
        let names: HashSet<_> = declarations.iter().map(|t| t.name.as_str()).collect();
        let callbacks: Vec<_> = tools
            .iter()
            .filter_map(|tool| {
                let owner = tool.preparation_owner()?;
                let name = &tool.schema().name;
                (names.contains(name.as_str()) && hooks.prepares_loadout(owner, name))
                    .then_some((owner, tool))
            })
            .collect();
        if callbacks.is_empty() {
            return;
        }
        let binding = self.session.binding_id();
        let Ok(snapshot) = self.tool_registry_snapshot() else {
            return;
        };
        // Do not send an old run's registry to a reloaded plugin, or apply a
        // response to the next selection, even when tool names are reused.
        let current = || {
            if signal.is_cancelled()
                || self.session.binding_id() != binding
                || !hooks.has_execution_hook("prepare_loadout")
            {
                return false;
            }
            let inner = self.inner.lock().unwrap();
            !inner.closed
                && !inner.exact_resources
                && inner.tool_revision.to_string() == snapshot.revision
                && inner
                    .provider_hooks
                    .as_ref()
                    .is_some_and(|h| Arc::ptr_eq(h, hooks))
        };
        if !current() {
            return;
        }
        let registered: Vec<_> = snapshot
            .loadout
            .registered
            .iter()
            .map(|t| entry(t.as_ref()))
            .collect();
        let original: Vec<_> = tools
            .iter()
            .filter(|t| names.contains(t.schema().name.as_str()))
            .map(|t| entry(t.as_ref()))
            .collect();
        let mut changes = Changes::default();
        for (owner, tool) in callbacks {
            if !current() {
                return;
            }
            let name = &tool.schema().name;
            let pinned = || {
                tool.is_current()
                    && tool.preparation_owner() == Some(owner)
                    && snapshot.effective.contains(name)
                    && snapshot.loadout.registered.iter().any(|t| {
                        t.schema().name == *name
                            && t.is_current()
                            && t.preparation_owner() == Some(owner)
                            && t.live_registration_token() == tool.live_registration_token()
                    })
            };
            if !pinned() {
                continue;
            }
            let callable: Vec<_> = tools
                .iter()
                .filter(|child| {
                    child.is_current()
                        && !child.hidden()
                        && !child.model_only()
                        && child.schema().name != *name
                        && (!child.codemode_only() || tool.is_codemode_entry())
                        && tool
                            .reaches_tools()
                            .is_none_or(|scope| scope.permits(&child.schema().name))
                })
                .map(|t| entry(t.as_ref()))
                .collect();
            let event = json!({"owner":owner,"toolName":name,"sessionId":self.session_id(),
                "includePending":snapshot.follows_registry && tool.is_codemode_entry()
                    && !matches!(tool.reaches_tools(),Some(rpi_agent::ToolReachability::Names(_))),
                "registered":registered,"declared":original,"callable":callable});
            let response = hooks
                .execution_hook("prepare_loadout", event, signal.child_token())
                .await;
            if !current() || !pinned() {
                return;
            }
            if let Ok(Some(value)) = response {
                changes.accept(value, &names);
            }
        }
        drop(names);
        let hidden: HashSet<_> = changes.hidden_declarations.into_iter().collect();
        declarations.retain_mut(|tool| {
            if hidden.contains(&tool.name) {
                return false;
            }
            if let Some(text) = changes.descriptions.remove(&tool.name) {
                tool.description = text;
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_loadout_patches_cannot_partially_hide_or_rewrite_tools() {
        let mut changes = Changes::default();
        let declared = HashSet::from(["one", "two"]);
        for patch in [
            json!({"descriptions":{"one":"bad"},"hiddenDeclarations":["unknown"]}),
            json!({"descriptions":{"one":"bad"},"parameters":{}}),
            json!({"descriptions":{"missing":"bad"},"hiddenDeclarations":["two"]}),
            json!({"descriptions":{"one":"  "},"hiddenDeclarations":["two"]}),
            json!({"descriptions":{"one":"é".repeat(4097)},"hiddenDeclarations":["two"]}),
        ] {
            changes.accept(patch, &declared);
            assert!(changes.descriptions.is_empty() && changes.hidden_declarations.is_empty());
        }
    }
}
