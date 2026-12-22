//! A grant follows the exact plugin registration and the bound session generation.
use super::*;
use crate::{ExtensionSession, ToolCallContext};
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    path::PathBuf,
};

/// Additional per-run permission. A matching basic boundary grant is still required.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContinuationGrant {
    plugin: PathBuf,
    max_continuations: NonZeroU32,
}

struct BoundaryHandler {
    callback: JsonTransformHandler,
    context_drafts: bool,
    max_continuations: u32,
}

pub(crate) struct BoundaryGrants {
    handlers: Vec<BoundaryHandler>,
    context: ToolCallContext,
}
impl ExtensionSession {
    pub fn activate_before_settle(
        &self,
        paths: Vec<PathBuf>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_boundary("agent_before_settle", paths, vec![], vec![], context)
    }
    /// Input edits require a separate per-library opt-in.
    pub fn activate_input_edits(
        &self,
        paths: Vec<PathBuf>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_boundary("message_end_input", paths, vec![], vec![], context)
    }
    /// A second explicit grant is required to change the model history projection.
    pub fn activate_before_settle_drafts(
        &self,
        paths: Vec<PathBuf>,
        drafts: Vec<PathBuf>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_before_settle_policy(paths, drafts, vec![], context)
    }
    pub fn activate_before_settle_policy(
        &self,
        paths: Vec<PathBuf>,
        drafts: Vec<PathBuf>,
        continuations: Vec<ContinuationGrant>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_boundary("agent_before_settle", paths, drafts, continuations, context)
    }
    fn activate_boundary(
        &self,
        kind: &str,
        paths: Vec<PathBuf>,
        drafts: Vec<PathBuf>,
        continuations: Vec<ContinuationGrant>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let mut seen = HashSet::new();
        if paths.len() > 32
            || paths
                .iter()
                .any(|p| !p.is_absolute() || !seen.insert(crate::grant_path::identity(p)))
        {
            return Err("expected up to 32 unique absolute plugin paths".into());
        }
        let owners: HashSet<_> = self
            .routable_plugins()
            .filter(|(path, _)| seen.contains(*path))
            .filter_map(|(_, bridge)| bridge.live_tool_owner())
            .collect();
        let mut enabled = HashSet::new();
        if drafts.len() > 32
            || drafts
                .iter()
                .any(|p| !p.is_absolute() || !enabled.insert(crate::grant_path::identity(p)))
        {
            return Err("invalid context draft grants".into());
        }
        let draft_owners: HashSet<_> = self
            .routable_plugins()
            .filter(|(path, _)| enabled.contains(*path))
            .filter_map(|(_, bridge)| bridge.live_tool_owner())
            .collect();
        let mut limits = HashMap::new();
        if continuations.len() > 32
            || continuations.iter().any(|grant| {
                !grant.plugin.is_absolute()
                    || limits
                        .insert(
                            crate::grant_path::identity(&grant.plugin),
                            grant.max_continuations.get(),
                        )
                        .is_some()
            })
        {
            return Err("invalid or duplicate continuation grants".into());
        }
        let owner_limits: HashMap<_, _> = self
            .routable_plugins()
            .filter_map(|(path, bridge)| Some((bridge.live_tool_owner()?, *limits.get(path)?)))
            .collect();
        let handlers = snapshot
            .tool_hooks
            .iter()
            .filter(|h| h.kind == kind && owners.contains(&h.owner))
            .map(|h| BoundaryHandler {
                callback: h.handler,
                context_drafts: draft_owners.contains(&h.owner),
                max_continuations: owner_limits.get(&h.owner).copied().unwrap_or(1),
            })
            .collect();
        let slot = if kind == "message_end_input" {
            &snapshot.input_grants
        } else {
            &snapshot.boundary_grants
        };
        slot.set(BoundaryGrants { handlers, context })
            .map_err(|_| "boundary policy already installed".into())
    }
}
impl BoundaryGrants {
    pub(super) fn active(&self) -> bool {
        !self.handlers.is_empty()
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
            return Err("stale boundary".into());
        }
        if event["kind"] == "message_end_input" {
            event["kind"] = json!("message_end");
            event["input"] = json!(true);
            let mut changed = false;
            for handler in &self.handlers {
                if !current() {
                    return Err("input editor retired".into());
                }
                let input = event.to_string();
                if input.len() > 4 * 1024 * 1024 {
                    return Ok(None);
                }
                match invoke(handler.callback, &input) {
                    Ok(Decision::Continue {}) => {}
                    Ok(Decision::Replace { value })
                        if rpi_agent::message_end::valid_replacement(&event["message"], &value) =>
                    {
                        event["message"] = value;
                        changed = true;
                    }
                    _ => tracing::warn!("ignored invalid input edit"),
                }
            }
            if !current() {
                return Err("input editor retired".into());
            }
            return Ok(changed.then(|| event["message"].take()));
        }
        let index = event
            .as_object_mut()
            .and_then(|e| e.remove("handlerIndex"))
            .and_then(|v| v.as_u64())
            .and_then(|i| usize::try_from(i).ok())
            .ok_or("missing handler index")?;
        let Some(handler) = self.handlers.get(index) else {
            return Ok(None);
        };
        let advanced = handler.context_drafts;
        let used = event["continuationsUsed"].as_u64().unwrap_or_default();
        event["maxContinuations"] = json!(handler.max_continuations);
        if used >= u64::from(handler.max_continuations) {
            event["context"]["canContinue"] = json!(false);
        }
        event["contextDrafts"] = json!(advanced);
        let input = event.to_string();
        if input.len() > 4 * 1024 * 1024 {
            return Err("boundary preview exceeds 4 MiB".into());
        }
        let decision = invoke(handler.callback, &input);
        if !current() {
            return Err("boundary retired".into());
        }
        let patch = match decision {
            Ok(Decision::Replace { value }) => value,
            Ok(Decision::Continue {}) => json!({}),
            _ => {
                tracing::warn!("ignored invalid boundary response");
                json!({})
            }
        };
        let patch = if !advanced
            && patch["entries"].as_array().is_some_and(|entries| {
                entries.iter().any(|entry| {
                    matches!(entry["type"].as_str(), Some("context_edit" | "compaction"))
                        || entry["content"]
                            .as_array()
                            .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "image"))
                })
            }) {
            json!({})
        } else {
            patch
        };
        Ok(Some(
            json!({"patch":patch,"more":index+1<self.handlers.len(),"maxContinuations":handler.max_continuations}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    rpi_plugin_sdk::string_handler! {fn respond(input,out,_data){
        let v:Value=serde_json::from_str(input).unwrap();
        assert!(v.get("handlerIndex").is_none());
        i32::from(!out.write(json!({"action":"replace","value":{"continue":true}}).to_string()))
    }}
    #[test]
    fn hooks_require_current_session_generation_and_registration() {
        let registry = crate::ExtensionRegistry::new();
        let snapshot = registry.snapshot();
        let context = ToolCallContext::new("fixture");
        context.set_session_id("original");
        let grants = BoundaryGrants {
            handlers: vec![BoundaryHandler {
                context_drafts: false,
                max_continuations: 1,
                callback: JsonTransformHandler {
                    handler: respond,
                    plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                    user_data: std::ptr::null_mut(),
                },
            }],
            context: context.clone(),
        };
        let cancel = CancellationToken::new();
        let call = |id, token: &CancellationToken, binding| {
            grants.apply(
                &snapshot,
                token,
                json!({"handlerIndex":0,"sessionId":id}),
                binding,
            )
        };
        assert!(!snapshot.has_execution_hook("agent_before_settle"));
        let old = grants.binding();
        assert_eq!(
            call("original", &cancel, old.clone()).unwrap().unwrap()["patch"]["continue"],
            true
        );
        assert!(call("other", &cancel, old.clone()).is_err());
        context.set_session_id("original");
        assert!(call("original", &cancel, old).is_err());
        cancel.cancel();
        assert!(call("original", &cancel, grants.binding()).is_err());
        registry.invalidate();
        assert!(call("original", &CancellationToken::new(), grants.binding()).is_err());
    }
}
