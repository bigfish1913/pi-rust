//! Request-local declaration projection. Keep the execution registry untouched.
use crate::{AgentContext, AgentEmitter, AgentLoopConfig, AgentTool};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Changes {
    descriptions: BTreeMap<String, String>,
    hidden_declarations: Vec<String>,
}
fn entry(tool: &dyn AgentTool) -> Value {
    let mut value = crate::agent_tool::catalog_entry(tool);
    value["exposure"] = json!(tool.exposure());
    value["promptGuidelines"] = json!(tool.prompt_guidelines());
    value
}
pub(crate) async fn prepare(
    context: &AgentContext,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
    request: &mut rpi_ai::types::Context,
) {
    let Some(hooks) = config
        .provider_hooks
        .as_ref()
        .filter(|h| h.has_execution_hook("prepare_loadout"))
    else {
        return;
    };
    let declared: Vec<_> = context
        .tools
        .iter()
        .filter(|t| !t.hidden() && !t.codemode_only() && t.is_current())
        .collect();
    let callbacks: Vec<_> = declared
        .iter()
        .filter_map(|tool| {
            let owner = tool.preparation_owner()?;
            hooks
                .prepares_loadout(owner, &tool.schema().name)
                .then_some((owner, *tool))
        })
        .collect();
    if callbacks.is_empty() {
        return;
    }
    let Some((registry, follows)) = emit.loadout_registry() else {
        return;
    };
    let registered: Vec<_> = registry
        .iter()
        .filter(|t| t.is_current())
        .map(|t| entry(t.as_ref()))
        .collect();
    let original: Vec<_> = declared.iter().map(|t| entry(t.as_ref())).collect();
    let names: HashSet<_> = declared.iter().map(|t| t.schema().name.as_str()).collect();
    let mut hidden = HashSet::new();
    let mut descriptions = BTreeMap::new();
    for (owner, tool) in callbacks {
        if !tool.is_current() || config.signal.is_cancelled() {
            continue;
        }
        let callable: Vec<_> = context
            .tools
            .iter()
            .filter(|child| {
                child.is_current()
                    && !child.hidden()
                    && !child.model_only()
                    && (!child.codemode_only() || tool.is_codemode_entry())
                    && tool
                        .reaches_tools()
                        .is_none_or(|scope| scope.permits(&child.schema().name))
            })
            .map(|t| entry(t.as_ref()))
            .collect();
        let event = json!({"owner":owner,"toolName":tool.schema().name,"sessionId":config.session_id,
            "includePending":follows && tool.is_codemode_entry() && !matches!(tool.reaches_tools(),Some(crate::ToolReachability::Names(_))),
            "registered":registered,"declared":original,"callable":callable});
        let Ok(Some(value)) = hooks
            .execution_hook("prepare_loadout", event, config.signal.child_token())
            .await
        else {
            continue;
        };
        if !tool.is_current() || config.signal.is_cancelled() {
            continue;
        }
        let Ok(patch) = serde_json::from_value::<Changes>(value) else {
            continue;
        };
        if patch.descriptions.iter().any(|(name, text)| {
            !names.contains(name.as_str()) || text.len() > 8192 || text.trim().is_empty()
        }) || patch
            .hidden_declarations
            .iter()
            .any(|name| !names.contains(name.as_str()))
        {
            continue;
        }
        hidden.extend(patch.hidden_declarations);
        descriptions.extend(patch.descriptions);
    }
    request.tools.retain_mut(|t| {
        if !names.contains(t.name.as_str()) || hidden.contains(&t.name) {
            return false;
        }
        if let Some(text) = descriptions.remove(&t.name) {
            t.description = text;
        }
        true
    });
}
