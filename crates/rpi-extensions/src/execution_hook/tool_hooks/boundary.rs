//! The before-settle grant is independent of input editing and tool outcomes.
use super::{
    invoke, json, CancellationToken, Decision, ExtensionSession, HashSet, JsonTransformHandler,
    PathBuf, RegistrySnapshot, ToolCallContext, Value,
};
use std::num::NonZeroU32;

/// Additional per-run permission for one user-approved library.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContinuationGrant {
    plugin: PathBuf,
    max_continuations: NonZeroU32,
}

/// A validated list can be discarded independently of the basic settlement grant.
#[derive(Default)]
pub struct ContinuationPolicy(Vec<ContinuationGrant>);

impl TryFrom<Vec<ContinuationGrant>> for ContinuationPolicy {
    type Error = String;

    fn try_from(grants: Vec<ContinuationGrant>) -> Result<Self, String> {
        let mut seen = HashSet::new();
        if grants.len() > 32
            || grants.iter().any(|g| {
                !g.plugin.is_absolute() || !seen.insert(crate::grant_path::identity(&g.plugin))
            })
        {
            return Err("expected up to 32 unique absolute plugin paths".into());
        }
        Ok(Self(grants))
    }
}

struct BoundaryHandler {
    callback: JsonTransformHandler,
    advanced: bool,
    limit: u32,
}

pub(crate) struct BoundaryGrants {
    handlers: Vec<BoundaryHandler>,
    context: ToolCallContext,
}
impl ExtensionSession {
    /// Activate only handlers belonging to the exact user-approved libraries.
    pub fn activate_before_settle(
        &self,
        paths: Vec<PathBuf>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_before_settle_drafts(paths, Vec::new(), context)
    }

    /// The two grants must identify the same loaded registration. A draft
    /// grant by itself never exposes a preview or installs a handler.
    pub fn activate_before_settle_drafts(
        &self,
        paths: Vec<PathBuf>,
        drafts: Vec<PathBuf>,
        context: ToolCallContext,
    ) -> Result<(), String> {
        self.activate_before_settle_policy(paths, drafts, ContinuationPolicy::default(), context)
    }

    /// Additional continuations require an independently granted registration.
    pub fn activate_before_settle_policy(
        &self,
        paths: Vec<PathBuf>,
        drafts: Vec<PathBuf>,
        policy: ContinuationPolicy,
        context: ToolCallContext,
    ) -> Result<(), String> {
        let Some(snapshot) = self.snapshot() else {
            return Ok(());
        };
        let resolve = |paths: &[PathBuf]| -> Result<HashSet<u64>, String> {
            let mut seen = HashSet::new();
            if paths.len() > 32
                || paths
                    .iter()
                    .any(|p| !p.is_absolute() || !seen.insert(crate::grant_path::identity(p)))
            {
                return Err("expected up to 32 unique absolute plugin paths".into());
            }
            Ok(self
                .routable_plugins()
                .filter(|(path, _)| seen.contains(&crate::grant_path::identity(path)))
                .filter_map(|(_, bridge)| bridge.live_tool_owner())
                .collect())
        };
        let owners = resolve(&paths)?;
        let advanced = resolve(&drafts)?;
        let limits: std::collections::HashMap<_, _> = self
            .routable_plugins()
            .filter_map(|(path, bridge)| {
                let owner = bridge.live_tool_owner()?;
                let grant = policy.0.iter().find(|g| {
                    crate::grant_path::identity(&g.plugin) == crate::grant_path::identity(path)
                })?;
                Some((owner, grant.max_continuations.get()))
            })
            .collect();
        let handlers = snapshot
            .tool_hooks
            .iter()
            .filter(|h| h.kind == "agent_before_settle" && owners.contains(&h.owner))
            .map(|h| BoundaryHandler {
                callback: h.handler,
                advanced: advanced.contains(&h.owner),
                limit: limits.get(&h.owner).copied().unwrap_or(1),
            })
            .collect();
        snapshot
            .boundary_grants
            .set(BoundaryGrants { handlers, context })
            .map_err(|_| "boundary policy already installed".into())
    }
}
impl BoundaryGrants {
    pub(in crate::execution_hook) fn active(&self) -> bool {
        !self.handlers.is_empty()
    }
    pub(in crate::execution_hook) fn binding(&self) -> Option<(String, u64)> {
        self.context.event_session()
    }
    pub(in crate::execution_hook) fn apply(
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
        let index = event
            .as_object_mut()
            .and_then(|e| e.remove("handlerIndex"))
            .and_then(|v| v.as_u64())
            .and_then(|i| usize::try_from(i).ok())
            .ok_or("missing handler index")?;
        let Some(handler) = self.handlers.get(index) else {
            return Ok(None);
        };
        let used = event["continuationsUsed"]
            .as_u64()
            .ok_or("missing continuation count")?;
        let eligible = event
            .as_object_mut()
            .and_then(|event| event.remove("continuationEligible"))
            == Some(Value::Bool(true));
        let context = event["context"]
            .as_object_mut()
            .ok_or("missing boundary context")?;
        context.insert(
            "canContinue".into(),
            json!(eligible && used < u64::from(handler.limit)),
        );
        event["maxContinuations"] = json!(handler.limit);
        event["contextDrafts"] = json!(handler.advanced);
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
        Ok(Some(json!({
            "patch": patch, "more": index + 1 < self.handlers.len(),
            "contextDrafts": handler.advanced, "maxContinuations": handler.limit,
        })))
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
    fn continuation_limits_require_unique_absolute_paths_and_positive_counts() {
        let path = std::env::current_exe().unwrap();
        let policy = |value| {
            serde_json::from_value::<Vec<ContinuationGrant>>(value)
                .ok()
                .and_then(|grants| ContinuationPolicy::try_from(grants).ok())
        };
        let grants = |count: usize| {
            (0..count)
                .map(|i| {
                    let plugin = path.with_file_name(format!("fixture-{i}"));
                    json!({"plugin": plugin, "maxContinuations": 3})
                })
                .collect::<Vec<_>>()
        };
        assert!(policy(json!(grants(32))).is_some());
        assert!(policy(json!(grants(33))).is_none());
        assert!(policy(json!([{"plugin":"relative","maxContinuations":3}])).is_none());
        assert!(policy(
            json!([{"plugin":path,"maxContinuations":1},{"plugin":path,"maxContinuations":3}])
        )
        .is_none());
        for count in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!("2"),
            json!(4294967296u64),
            Value::Null,
        ] {
            assert!(policy(json!([{"plugin":path,"maxContinuations":count}])).is_none());
        }
    }

    rpi_plugin_sdk::string_handler! {fn preview(input,out,_data){
        let event:Value=serde_json::from_str(input).unwrap();
        assert!(event.get("continuationEligible").is_none());
        i32::from(!out.write(json!({"action":"replace","value":{
            "continue":event["context"]["canContinue"], "maxContinuations":999
        }}).to_string()))
    }}

    #[test]
    fn preview_and_host_limit_are_specific_to_each_callback() {
        let registry = crate::ExtensionRegistry::new();
        let snapshot = registry.snapshot();
        let context = ToolCallContext::new("fixture");
        context.set_session_id("test");
        let grants = BoundaryGrants {
            handlers: [1, 3]
                .into_iter()
                .map(|limit| BoundaryHandler {
                    callback: JsonTransformHandler {
                        handler: preview,
                        plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                        user_data: std::ptr::null_mut(),
                    },
                    limit,
                    advanced: false,
                })
                .collect(),
            context,
        };
        for (index, limit) in [(0, 1), (1, 3)] {
            for (used, eligible) in [(0, true), (1, true), (2, false), (3, true)] {
                let reply = grants
                    .apply(
                        &snapshot,
                        &CancellationToken::new(),
                        json!({
                            "handlerIndex":index,"sessionId":"test","continuationsUsed":used,
                            "continuationEligible":eligible,"context":{},"maxContinuations":999,
                        }),
                        grants.binding(),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(reply["patch"]["continue"], eligible && used < limit);
                assert_eq!(reply["maxContinuations"], limit);
            }
        }
    }

    #[test]
    fn hooks_require_current_session_generation_and_registration() {
        let registry = crate::ExtensionRegistry::new();
        let snapshot = registry.snapshot();
        let context = ToolCallContext::new("fixture");
        context.set_session_id("original");
        let grants = BoundaryGrants {
            handlers: vec![BoundaryHandler {
                callback: JsonTransformHandler {
                    handler: respond,
                    plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                    user_data: std::ptr::null_mut(),
                },
                advanced: false,
                limit: 1,
            }],
            context: context.clone(),
        };
        let cancel = CancellationToken::new();
        let call = |id, token: &CancellationToken, binding| {
            grants.apply(
                &snapshot,
                token,
                json!({"handlerIndex":0,"sessionId":id,"continuationsUsed":0,"context":{}}),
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
