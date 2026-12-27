//! A usage grant belongs to one registration. Only its invocation bridges share it.
use super::ActionBridge;
use crate::{ExtensionSession, ToolCallContext};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Grant {
    policy: OnceLock<(String, ToolCallContext)>,
    retired: CancellationToken,
}

impl Grant {
    pub(super) fn active(&self) -> bool {
        self.policy.get().is_some() && !self.retired.is_cancelled()
    }

    pub(super) fn retire(&self) {
        self.retired.cancel();
    }
}

impl ExtensionSession {
    /// Match the canonical identities captured by the loader. A malformed
    /// policy must never authorize an earlier item from the same list.
    pub fn activate_plugin_usage(
        &self,
        paths: &[PathBuf],
        context: ToolCallContext,
    ) -> Result<(), String> {
        let mut seen = HashSet::new();
        if paths.len() > 128
            || paths
                .iter()
                .any(|p| !p.is_absolute() || !seen.insert(crate::grant_path::identity(p)))
        {
            return Err("expected at most 128 unique absolute plugin paths".into());
        }
        let mut grants = Vec::new();
        for (path, bridge) in self.routable_plugins() {
            if seen.contains(&crate::grant_path::identity(path)) {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or("invalid plugin name")?;
                if bridge.live_tool_owner().is_none() || bridge.usage_grant.policy.get().is_some() {
                    return Err("usage registration unavailable".into());
                }
                grants.push((&bridge.usage_grant, name));
            }
        }
        for (grant, name) in grants {
            grant
                .policy
                .set((name.to_owned(), context.clone()))
                .map_err(|_| "usage policy already installed")?;
        }
        Ok(())
    }
}

impl ActionBridge {
    pub(super) fn prepare_usage(
        self: &Arc<Self>,
        mut args: Value,
    ) -> Result<(Value, Box<dyn FnOnce(String) -> bool + Send>), String> {
        let (plugin, context) = self
            .usage_grant
            .policy
            .get()
            .ok_or("plugin usage is not authorized")?;
        let binding = context.event_session().ok_or("missing usage session")?;
        let fields = args.as_object_mut().ok_or("invalid usage envelope")?;
        let usage = fields.remove("usage").ok_or("usage is required")?;
        if fields
            .get("kind")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty() || s.len() > 64)
        {
            return Err("usage kind must contain 1–64 bytes".into());
        }
        for (key, value) in fields.iter() {
            if !matches!(key.as_str(), "kind" | "provider" | "model" | "note")
                || value.as_str().is_none_or(|s| s.len() > 1024)
            {
                return Err("unexpected or invalid usage field".into());
            }
        }
        fields.insert("plugin".into(), json!(plugin));
        if let Some(call) = &self.invocation {
            fields.insert(
                "toolCallId".into(),
                json!(call.tool_call_id.as_ref().ok_or("missing usage tool id")?),
            );
            if let Some(parent) = &call.parent {
                fields.insert("parentToolCallId".into(), json!(parent.parent_id));
                fields.insert("rootToolCallId".into(), json!(parent.root_id));
                fields.insert("rootToolName".into(), json!(parent.root_name));
            }
        }
        let bridge = self.clone();
        let context = context.clone();
        let current = move |session: String| {
            bridge.is_active()
                && bridge.usage_grant.active()
                && bridge
                    .invocation
                    .as_ref()
                    .is_none_or(|i| !i.child && !i.signal.is_cancelled())
                && session == binding.0
                && context.event_session() == Some(binding)
        };
        Ok((json!({"usage":usage,"details":args}), Box::new(current)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::runtime_tests::{call_action, Host};
    use rpi_plugin_sdk::RuntimeActionId::{AppendUsage, GetCapabilities};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_granted_registration_can_attribute_usage() {
        let root = ActionBridge::new(tokio::runtime::Handle::current(), Arc::new(Host::default()));
        let plugin = root.for_plugin("same");
        let other = root.for_plugin("same");
        let context = ToolCallContext::new("fixture");
        context.set_session_id("session");
        let payload = json!({"kind":"test", "usage":rpi_ai::Usage::zero()});
        let append = |bridge: &Arc<ActionBridge>, args| {
            call_action(AppendUsage, bridge.user_data() as usize, args)
        };
        assert_eq!(append(&plugin, payload.clone()).0, 1);
        plugin
            .usage_grant
            .policy
            .set(("meter".into(), context.clone()))
            .unwrap();
        assert_eq!(
            call_action(GetCapabilities, plugin.user_data() as usize, json!({})).1
                ["appendUsageGranted"],
            true
        );
        assert_eq!(append(&other, payload.clone()).0, 1);
        let (rc, row) = append(&plugin, payload.clone());
        assert_eq!(rc, 0);
        assert_eq!(row["details"], json!({"kind":"test", "plugin":"meter"}));
        for field in [
            "plugin",
            "toolCallId",
            "parentToolCallId",
            "rootToolCallId",
            "rootToolName",
            "runId",
            "entryId",
            "lane",
        ] {
            let mut forged = payload.clone();
            forged[field] = json!("forged");
            assert_eq!(append(&plugin, forged).0, 1, "{field}");
        }
        let signal = CancellationToken::new();
        let invocation = plugin.for_tool_invocation(false, signal.clone(), Some("real".into()));
        let child =
            plugin.for_tool_invocation(true, CancellationToken::new(), Some("child".into()));
        assert_eq!(append(&invocation, payload.clone()).0, 1);
        let mut keyed = payload.clone();
        keyed["__rpiRuntimeKey"] = json!(child.invocation_key());
        assert_eq!(append(&plugin, keyed.clone()).0, 1);
        assert_eq!(append(&child, keyed.clone()).0, 1);
        assert_eq!(append(&invocation, keyed.clone()).0, 1);
        keyed["__rpiRuntimeKey"] = json!(invocation.invocation_key());
        assert_eq!(
            append(&invocation, keyed.clone()).1["details"]["toolCallId"],
            "real"
        );
        let (_, pending) = invocation.prepare_usage(payload.clone()).unwrap();
        signal.cancel();
        assert!(!pending("session".into()));
        assert_eq!(append(&invocation, keyed).0, 1);
        let (_, pending) = plugin.prepare_usage(payload.clone()).unwrap();
        context.set_session_id("session");
        assert!(!pending("session".into()));
        let (_, pending) = plugin.prepare_usage(payload.clone()).unwrap();
        plugin.retire_live_tools();
        assert!(!pending("session".into()));
        assert_eq!(append(&plugin, payload).0, 1);
    }
}
