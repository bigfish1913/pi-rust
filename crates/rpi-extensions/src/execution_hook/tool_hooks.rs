//! Native preparers see only the registering instance's calls. Outcome changes
//! need an independent grant and never receive arguments or result content.
use super::{invoke, Decision, JsonTransformHandler};
use crate::{ExtensionSession, RegistrySnapshot, ToolCallContext};
use serde_json::{json, Value};
use std::{collections::HashSet, path::PathBuf};
use tokio_util::sync::CancellationToken;

mod discovery;
pub(crate) use discovery::ToolRoutes;
pub use discovery::{LoadoutGrant, ToolDiscoveryGrant};
mod boundary;
pub(crate) use boundary::BoundaryGrants;
pub use boundary::{ContinuationGrant, ContinuationPolicy};

#[derive(Clone)]
pub(crate) struct ToolHook {
    pub kind: String,
    owner: u64,
    handler: JsonTransformHandler,
}

pub(super) fn register(kind: &str, handler: JsonTransformHandler) -> i32 {
    crate::with_current_api(|api| {
        let owner = api.action_bridge.as_ref()?.live_tool_owner()?;
        api.with_registry(|registry| {
            if registry.deferred_registration || registry.tool_hooks.iter().any(|h| h.kind == kind)
            {
                return 2;
            }
            registry.tool_hooks.push(ToolHook {
                kind: kind.to_owned(),
                owner,
                handler,
            });
            0
        })
    })
    .flatten()
    .unwrap_or(-1)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolOutcomeGrant {
    plugin: PathBuf,
    tool: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    usage: bool,
}

pub(crate) struct OutcomeGrants {
    routes: Vec<(u64, String, bool, bool)>,
    context: ToolCallContext,
}

impl OutcomeGrants {
    pub(super) fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
}

pub(crate) struct MessageEditGrants {
    owners: Vec<u64>,
    context: ToolCallContext,
}

impl MessageEditGrants {
    pub(super) fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }
}

impl ExtensionSession {
    /// Bind the user's policy to this loaded generation only. No wildcard,
    /// project setting, or earlier `tool_result` registration grants access.
    pub fn activate_tool_outcomes(
        &self,
        grants: &[ToolOutcomeGrant],
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        if grants.len() > 128 {
            return Err("too many tool outcome grants".into());
        }
        let mut seen = HashSet::new();
        let mut routes = Vec::new();
        for grant in grants {
            let plugin = crate::grant_path::identity(&grant.plugin);
            if !grant.plugin.is_absolute()
                || grant.tool.is_empty()
                || grant.tool.len() > 200
                || !grant
                    .tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !(grant.is_error || grant.usage)
                || !seen.insert((plugin.clone(), &grant.tool))
            {
                return Err("invalid or duplicate tool outcome grant".into());
            }
            if let Some(owner) = self.routable_plugins().find_map(|(path, bridge)| {
                (crate::grant_path::identity(path) == plugin)
                    .then(|| bridge.live_tool_owner())
                    .flatten()
            }) {
                if snapshot
                    .tool_hooks
                    .iter()
                    .any(|h| h.kind == "tool_outcome" && h.owner == owner)
                {
                    routes.push((owner, grant.tool.clone(), grant.is_error, grant.usage));
                }
            }
        }
        snapshot
            .outcome_grants
            .set(OutcomeGrants { routes, context })
            .map_err(|_| "tool outcome grants already installed".into())
    }
}

impl RegistrySnapshot {
    pub(super) fn message_edit_grants(&self, kind: &str) -> Option<&MessageEditGrants> {
        match kind {
            "message_end_input" => self.input_edit_grants.get(),
            "message_end_edit" => self.generated_edit_grants.get(),
            _ => None,
        }
    }
}

impl ExtensionSession {
    /// Bind the separate user-approved input-edit policy to this plugin generation.
    pub fn activate_input_edits(
        &self,
        grants: &[PathBuf],
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let grants = snapshot.resolve_message_editors(
            "message_end_input",
            grants,
            128,
            self.registered_plugins(),
            context,
        )?;
        snapshot
            .input_edit_grants
            .set(grants)
            .map_err(|_| "input edit grants already installed".into())
    }

    /// Only canonical live registrations in the generated-message policy can edit output.
    pub fn activate_generated_edits(
        &self,
        grants: &[PathBuf],
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let grants = snapshot.resolve_message_editors(
            "message_end_edit",
            grants,
            32,
            self.routable_plugins(),
            context,
        )?;
        snapshot
            .generated_edit_grants
            .set(grants)
            .map_err(|_| "generated edit grants already installed".into())
    }
}

impl RegistrySnapshot {
    fn resolve_message_editors<'a>(
        &self,
        kind: &str,
        paths: &[PathBuf],
        limit: usize,
        plugins: impl Iterator<Item = (&'a std::path::Path, &'a std::sync::Arc<crate::ActionBridge>)>,
        context: ToolCallContext,
    ) -> Result<MessageEditGrants, String> {
        let mut seen = HashSet::new();
        if paths.len() > limit
            || paths
                .iter()
                .any(|p| !p.is_absolute() || !seen.insert(crate::grant_path::identity(p)))
        {
            return Err(format!(
                "expected up to {limit} unique absolute plugin paths"
            ));
        }
        let owners = plugins
            .filter(|(path, _)| seen.remove(&crate::grant_path::identity(path)))
            .filter_map(|(_, bridge)| bridge.live_tool_owner())
            .filter(|owner| {
                self.tool_hooks
                    .iter()
                    .any(|h| h.kind == kind && h.owner == *owner)
            })
            .collect();
        Ok(MessageEditGrants { owners, context })
    }
}

fn valid_usage(value: &Value) -> bool {
    let Ok(usage) = serde_json::from_value::<rpi_ai::types::Usage>(value.clone()) else {
        return false;
    };
    let cost = usage.cost;
    [
        usage.input,
        usage.output,
        usage.cache_read,
        usage.cache_write,
        usage.total_tokens,
        usage.reasoning.unwrap_or(0),
        usage.cache_write_1h.unwrap_or(0),
    ]
    .into_iter()
    .all(|n| (0..=u32::MAX as i64).contains(&n))
        && usage.reasoning.unwrap_or(0) <= usage.output
        && usage.cache_write_1h.unwrap_or(0) <= usage.cache_write
        && [
            cost.input,
            cost.output,
            cost.cache_read,
            cost.cache_write,
            cost.total,
        ]
        .into_iter()
        .all(|c| c.is_finite() && c >= 0.0)
}

fn routes<'a>(snapshot: &'a RegistrySnapshot, kind: &str) -> Option<&'a ToolRoutes> {
    match kind {
        "reaches_tools" => snapshot.discovery_grants.get(),
        "prepare_loadout" => snapshot.loadout_grants.get(),
        _ => None,
    }
}

pub(super) fn matches(snapshot: &RegistrySnapshot, kind: &str, event: &Value) -> bool {
    match kind {
        "reaches_tools" | "prepare_loadout" => {
            routes(snapshot, kind).is_some_and(|g| g.handler(event).is_some())
        }
        "prepare_arguments" => snapshot
            .tool_hooks
            .iter()
            .any(|h| h.kind == kind && Some(h.owner) == event["owner"].as_u64()),
        "tool_outcome" => snapshot.outcome_grants.get().is_some_and(|g| {
            g.routes
                .iter()
                .any(|(_, name, _, _)| event["toolName"].as_str() == Some(name.as_str()))
        }),
        "message_end_input" | "message_end_edit" => {
            snapshot.message_edit_grants(kind).is_some_and(|g| {
                g.owners.iter().any(|owner| {
                    snapshot
                        .tool_hooks
                        .iter()
                        .any(|h| h.kind == kind && h.owner == *owner)
                })
            })
        }
        _ => true,
    }
}

pub(super) fn binding(snapshot: &RegistrySnapshot, kind: &str) -> Option<(String, u64)> {
    if let Some(routes) = routes(snapshot, kind) {
        return routes.binding();
    }
    if let Some(grants) = snapshot.message_edit_grants(kind) {
        return grants.context.event_session();
    }
    snapshot
        .outcome_grants
        .get()
        .filter(|_| kind == "tool_outcome")
        .and_then(|g| g.context.event_session())
}

pub(super) fn apply(
    snapshot: &RegistrySnapshot,
    cancel: &CancellationToken,
    kind: &str,
    mut event: Value,
    binding: Option<(String, u64)>,
) -> Result<Option<Value>, String> {
    if matches!(kind, "reaches_tools" | "prepare_loadout") {
        return routes(snapshot, kind)
            .ok_or("tool route unavailable")?
            .apply(snapshot, cancel, kind, event, binding);
    }
    if matches!(kind, "message_end_input" | "message_end_edit") {
        let grants = snapshot
            .message_edit_grants(kind)
            .ok_or("message editing unavailable")?;
        let current = || {
            !cancel.is_cancelled()
                && snapshot.is_active()
                && binding.is_some()
                && grants.context.event_session() == binding
        };
        if binding
            .as_ref()
            .is_none_or(|(id, _)| event["sessionId"] != *id)
        {
            return Err("message editor session mismatch".into());
        }
        match (kind, event["message"]["kind"].as_str()) {
            ("message_end_input", Some("user" | "custom")) => {
                event["kind"] = json!("message_end");
                event["input"] = json!(true);
            }
            ("message_end_edit", Some("assistant" | "tool_result")) => {
                event = json!({"kind":"message_end", "message":event["message"].take()});
            }
            _ => return Err("message outside editor grant".into()),
        }
        let mut changed = false;
        for hook in snapshot
            .tool_hooks
            .iter()
            .filter(|h| h.kind == kind && grants.owners.contains(&h.owner))
        {
            if !current() {
                return Err("message editor retired".into());
            }
            let input = event.to_string();
            if input.len() > 4 * 1024 * 1024 {
                return Ok(None);
            }
            match invoke(hook.handler, &input) {
                Err(error) if kind == "message_end_input" => return Err(error),
                Ok(Decision::Continue {}) => {}
                Ok(Decision::Replace { value })
                    if rpi_agent::message_end::valid_replacement(&event["message"], &value) =>
                {
                    event["message"] = value;
                    changed = true;
                }
                _ => tracing::warn!("ignored invalid message edit"),
            }
        }
        if !current() {
            return Err("message editor retired".into());
        }
        return Ok(changed.then(|| event["message"].take()));
    }
    let grants = snapshot
        .outcome_grants
        .get()
        .filter(|_| kind == "tool_outcome");
    let current = || {
        !cancel.is_cancelled()
            && snapshot.is_active()
            && grants.is_none_or(|g| binding.is_some() && g.context.event_session() == binding)
    };
    let owner = event
        .as_object_mut()
        .and_then(|v| v.remove("owner"))
        .and_then(|v| v.as_u64());
    let mut changed = false;
    for hook in snapshot.tool_hooks.iter().filter(|h| h.kind == kind) {
        if !current() {
            return Err("tool hook retired".into());
        }
        if kind == "prepare_arguments" {
            if owner != Some(hook.owner) {
                continue;
            }
            let input = event.to_string();
            if input.len() > 4 * 1024 * 1024 {
                return Err("argument preparation input exceeds 4 MiB".into());
            }
            let decision = invoke(hook.handler, &input)?;
            if !current() {
                return Err("argument preparer retired".into());
            }
            return match decision {
                Decision::Continue {} => Ok(None),
                Decision::Replace {
                    value: value @ Value::Object(_),
                } => Ok(Some(value)),
                Decision::Block { reason } => Err(reason.chars().take(2048).collect()),
                _ => Err("invalid argument preparation response".into()),
            };
        }
        let Some((_, _, status, usage)) = grants.and_then(|g| {
            g.routes.iter().find(|(id, tool, _, _)| {
                hook.owner == *id && event["toolName"].as_str() == Some(tool.as_str())
            })
        }) else {
            continue;
        };
        let mut input = json!({"kind":kind,"toolName":event["toolName"],"toolCallId":event["toolCallId"],"value":{}});
        if *status {
            input["value"]["isError"] = event["value"]["isError"].clone();
        }
        if *usage {
            input["value"]["usage"] = event["value"]["usage"].clone();
        }
        let decision = invoke(hook.handler, &input.to_string())?;
        if !current() {
            return Err("tool outcome grant retired".into());
        }
        let fields = match decision {
            Decision::Continue {} => continue,
            Decision::Replace {
                value: Value::Object(fields),
            } => fields,
            _ => return Err("unsupported tool outcome decision".into()),
        };
        for (key, value) in fields {
            match key.as_str() {
                "isError" if *status && value.is_boolean() => (),
                "usage" if *usage && valid_usage(&value) => (),
                _ => return Err("invalid or unauthorized tool outcome field".into()),
            }
            event["value"][key] = value;
            changed = true;
        }
    }
    Ok(changed.then(|| event["value"].take()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtensionRegistry;

    rpi_plugin_sdk::string_handler! {
        fn test_callback(input, out, _data) {
            let input: Value = serde_json::from_str(input).unwrap();
            let patch = match input["toolCallId"].as_str() {
                Some("prepare") if input.get("owner").is_none() => json!({"text":input["value"]["old"]}),
                Some("clear") if input["value"].get("usage").is_none() => json!({"isError":false}),
                Some("meter") if input["value"].get("isError").is_none() => json!({"usage":rpi_ai::types::Usage::zero()}),
                Some("unauthorized") => json!({"isError":false,"usage":rpi_ai::types::Usage::zero()}),
                _ => return 2,
            };
            i32::from(!out.write(json!({"action":"replace","value":patch}).to_string()))
        }
    }

    fn registration(kind: &str, owner: u64) -> ToolHook {
        ToolHook {
            kind: kind.into(),
            owner,
            handler: JsonTransformHandler {
                handler: test_callback,
                plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                user_data: std::ptr::null_mut(),
            },
        }
    }

    rpi_plugin_sdk::string_handler! { fn edit(input, out, _data) {
        let mut event:Value = serde_json::from_str(input).unwrap();
        if event["kind"] != "message_end" || event.get("input").is_some() || event.get("sessionId").is_some() {return 1;}
        let text = &mut event["message"]["content"][0]["text"];
        *text = json!(format!("{}!",text.as_str().unwrap()));
        i32::from(!out.write(json!({"action":"replace","value":event["message"]}).to_string()))
    }}
    rpi_plugin_sdk::string_handler! { fn forge(input,out,_data) {
        let mut event:Value = serde_json::from_str(input).unwrap();
        event["message"]["role"] = json!("user");
        i32::from(!out.write(json!({"action":"replace","value":event["message"]}).to_string()))
    }}

    #[test]
    fn generated_edits_require_the_current_registration_session_and_message_kind() {
        let mut registry = ExtensionRegistry::new();
        let kind = "message_end_edit";
        for owner in 1..=4 {
            let mut hook = registration(kind, owner);
            hook.handler.handler = if owner == 2 { forge } else { edit };
            registry.tool_hooks.push(hook);
        }
        let snapshot = registry.snapshot();
        assert!(!snapshot.has_execution_hook(kind));
        let context = ToolCallContext::new("fixture");
        context.set_session_id("bound");
        assert!(snapshot
            .generated_edit_grants
            .set(MessageEditGrants {
                owners: vec![1, 2, 3],
                context: context.clone()
            })
            .is_ok());
        assert!(snapshot.has_execution_hook(kind));
        assert!(!snapshot.has_execution_hook("message_end"));
        assert!(!snapshot.has_execution_hook("message_end_input"));
        let event = json!({"sessionId":"bound","message":{"kind":"assistant","role":"assistant","content":[{"type":"text","text":"hello"}]}});
        let token = CancellationToken::new();
        let generation = context.event_session();
        let run = |event| apply(&snapshot, &token, kind, event, generation.clone());
        let result = run(event.clone()).unwrap().unwrap();
        assert_eq!(result["role"], "assistant");
        assert_eq!(result["content"][0]["text"], "hello!!");
        let mut wrong = event.clone();
        wrong["message"]["kind"] = json!("user");
        assert!(run(wrong).is_err());
        let mut other = event.clone();
        other["sessionId"] = json!("other");
        assert!(run(other).is_err());
        context.set_session_id("bound");
        assert!(run(event.clone()).is_err());
        token.cancel();
        assert!(apply(
            &snapshot,
            &token,
            kind,
            event.clone(),
            context.event_session()
        )
        .is_err());
        registry.invalidate();
        assert!(!snapshot.has_execution_hook(kind));
        assert!(apply(
            &snapshot,
            &CancellationToken::new(),
            kind,
            event,
            context.event_session()
        )
        .is_err());
    }

    #[test]
    fn argument_callbacks_are_registration_scoped_and_retire_with_the_registry() {
        let mut registry = ExtensionRegistry::new();
        registry
            .tool_hooks
            .push(registration("prepare_arguments", 4));
        assert_eq!(
            registry.registration_inventory().execution_hooks,
            ["prepare_arguments"]
        );
        let snapshot = registry.snapshot();
        let run = |owner| {
            apply(
                &snapshot,
                &CancellationToken::new(),
                "prepare_arguments",
                json!({"owner":owner,"toolCallId":"prepare","value":{"old":"yes"}}),
                None,
            )
        };
        assert_eq!(run(3).unwrap(), None);
        assert_eq!(run(4).unwrap(), Some(json!({"text":"yes"})));
        registry.invalidate();
        assert!(run(4).is_err());
    }

    #[test]
    fn outcome_fields_require_distinct_grants_and_current_binding() {
        let mut registry = ExtensionRegistry::new();
        registry.tool_hooks.push(registration("tool_outcome", 7));
        let snapshot = registry.snapshot();
        assert!(!snapshot.has_execution_hook("tool_outcome"));
        let context = ToolCallContext::new("fixture");
        context.set_session_id("original");
        let generation = context.event_session();
        assert!(snapshot
            .outcome_grants
            .set(OutcomeGrants {
                routes: vec![
                    (7, "read".into(), true, false),
                    (7, "query".into(), false, true)
                ],
                context: context.clone()
            })
            .is_ok());
        let run = |tool, id| {
            apply(
                &snapshot,
                &CancellationToken::new(),
                "tool_outcome",
                json!({"toolName":tool,"toolCallId":id,"value":{"isError":true,"usage":null}}),
                generation.clone(),
            )
        };
        assert_eq!(run("read", "clear").unwrap().unwrap()["isError"], false);
        assert_eq!(run("query", "meter").unwrap().unwrap()["usage"]["input"], 0);
        assert!(run("read", "unauthorized").is_err());
        assert_eq!(run("other", "clear").unwrap(), None);
        context.set_session_id("original");
        assert!(run("read", "clear").is_err());
    }

    #[test]
    fn invalid_usage_patches_are_not_counted() {
        let mut usage = json!(rpi_ai::types::Usage::zero());
        assert!(valid_usage(&usage));
        usage["reasoning"] = json!(1);
        assert!(!valid_usage(&usage));
        usage["output"] = json!(-1);
        assert!(!valid_usage(&usage));
        usage["output"] = json!(1);
        usage["cost"]["input"] = json!(-0.1);
        assert!(!valid_usage(&usage));
    }
}
