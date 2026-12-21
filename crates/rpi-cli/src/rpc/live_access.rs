//! Controller-only, ephemeral grants for a verified exact-default session.
use crate::session::{live_tool_allowed, ReloadContext};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Change {
    owner_id: u64,
    names: Vec<String>,
    allow: bool,
    expected_revision: u64,
}

pub(crate) fn supported(context: &ReloadContext) -> bool {
    context
        .extension_session
        .lock()
        .ok()
        .and_then(|s| s.live_tools())
        .is_some_and(|t| t.review_required())
}

pub(crate) fn command(
    context: Option<&ReloadContext>,
    harness: &rpi_harness::agent_harness::AgentHarness,
    state: &Value,
    msg: &Value,
    busy: bool,
) -> Result<Value, String> {
    let context = context.ok_or("missing resource controller")?;
    if state["enabled"] != true
        || state["selection"]["tools"]["mode"] != "default"
        || !state["hostId"].is_string()
        || msg["hostId"] != state["hostId"]
        || !state["sessionId"].is_string()
        || msg["sessionId"] != state["sessionId"]
    {
        return Err("live tool request does not match the exact host and session".into());
    }
    let session = context
        .extension_session
        .lock()
        .map_err(|_| "session unavailable")?
        .clone();
    let table = session.live_tools().ok_or("no live table")?;
    let identity = |owner| {
        session
            .live_owner_path(owner)
            .and_then(|path| session.loaded_paths().iter().position(|p| p == path))
    };
    if msg["type"] == "set_live_tool_access" {
        let change: Change = serde_json::from_value(msg["change"].clone())
            .map_err(|_| "invalid live tool decision")?;
        if busy && change.allow {
            return Err("wait for the active run before granting tools".into());
        }
        if identity(change.owner_id).is_none()
            || change.names.len() > 128
            || change
                .names
                .iter()
                .any(|name| !live_tool_allowed(name, &context.args))
        {
            return Err("unavailable plugin or reserved tool name".into());
        }
        let apply = || {
            table.review_names(
                change.expected_revision,
                change.owner_id,
                &change.names,
                change.allow,
            )
        };
        if change.allow {
            // The RPC flag covers prompt preparation. Plugin-initiated turns
            // enter the Harness directly and must be checked at commit too.
            harness.grant_live_tools_when_idle(apply)?;
        } else {
            apply()?;
        }
        context.live_refresher.run()?;
    }
    let mut result = table.review_state()?;
    result["hostId"] = state["hostId"].clone();
    result["sessionId"] = state["sessionId"].clone();
    if let Some(requests) = result["requests"].as_array_mut() {
        requests.retain_mut(|item| {
            let Some(index) = item["ownerId"].as_u64().and_then(identity) else {
                return false;
            };
            item["extensionIndex"] = json!(index);
            item["name"]
                .as_str()
                .is_some_and(|name| live_tool_allowed(name, &context.args))
        });
    }
    Ok(result)
}
