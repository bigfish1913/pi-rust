//! The before-settle grant is independent of input editing and tool outcomes.
use super::{
    invoke, json, CancellationToken, Decision, ExtensionSession, HashSet, JsonTransformHandler,
    PathBuf, RegistrySnapshot, ToolCallContext, Value,
};

pub(crate) struct BoundaryGrants {
    handlers: Vec<JsonTransformHandler>,
    context: ToolCallContext,
}
impl ExtensionSession {
    /// Activate only handlers belonging to the exact user-approved libraries.
    pub fn activate_before_settle(
        &self,
        paths: Vec<PathBuf>,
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
            .filter(|(path, _)| seen.contains(&crate::grant_path::identity(path)))
            .filter_map(|(_, bridge)| bridge.live_tool_owner())
            .collect();
        let handlers = snapshot
            .tool_hooks
            .iter()
            .filter(|h| h.kind == "agent_before_settle" && owners.contains(&h.owner))
            .map(|h| h.handler)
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
        let input = event.to_string();
        if input.len() > 4 * 1024 * 1024 {
            return Err("boundary preview exceeds 4 MiB".into());
        }
        let decision = invoke(*handler, &input);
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
        Ok(Some(
            json!({"patch":patch,"more":index+1<self.handlers.len()}),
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
            handlers: vec![JsonTransformHandler {
                handler: respond,
                plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                user_data: std::ptr::null_mut(),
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
