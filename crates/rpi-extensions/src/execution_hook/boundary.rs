//! User-authorized generated message edits bound to a plugin registration.
use super::*;
use crate::{ExtensionSession, ToolCallContext};
use std::{collections::HashSet, path::PathBuf};

pub(crate) struct GeneratedEditGrant {
    handlers: Vec<JsonTransformHandler>,
    context: ToolCallContext,
}

impl RegistrySnapshot {
    pub(super) fn generated_edit_grant(&self) -> Option<&GeneratedEditGrant> {
        self.generated_grants.get()
    }
}

impl ExtensionSession {
    pub fn activate_generated_edits(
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
                .any(|path| !path.is_absolute() || !seen.insert(path.clone()))
        {
            return Err("expected up to 32 unique absolute plugin paths".into());
        }
        let owners: HashSet<_> = self
            .routable_plugins()
            .filter(|(path, _)| seen.contains(*path))
            .filter_map(|(_, bridge)| bridge.live_tool_owner())
            .collect();
        let handlers = snapshot
            .tool_hooks
            .iter()
            .filter(|hook| hook.kind == "message_end_edit" && owners.contains(&hook.owner))
            .map(|hook| hook.handler)
            .collect();
        snapshot
            .generated_grants
            .set(GeneratedEditGrant { handlers, context })
            .map_err(|_| "generated edit policy already installed".into())
    }
}

impl GeneratedEditGrant {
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
            return Err("stale generated message editor".into());
        }
        let Some(kind) = event["message"]["kind"].as_str() else {
            return Err("missing message kind".into());
        };
        if !matches!(kind, "assistant" | "tool_result") {
            return Err("message outside generated edit grant".into());
        }
        event["kind"] = json!("message_end");
        let mut changed = false;
        for handler in &self.handlers {
            if !current() {
                return Err("generated message editor retired".into());
            }
            let input = event.to_string();
            if input.len() > 4 * 1024 * 1024 {
                return Ok(None);
            }
            match invoke(*handler, &input) {
                Ok(Decision::Continue {}) => {}
                Ok(Decision::Replace { value })
                    if rpi_agent::message_end::valid_replacement(&event["message"], &value) =>
                {
                    event["message"] = value;
                    changed = true;
                }
                _ => tracing::warn!("ignored invalid generated message edit"),
            }
        }
        Ok(changed.then(|| event["message"].take()))
    }
}
