//! User grants are installed once on a committed registration. Invocation
//! bridges share that endpoint. Reload creates an entirely new endpoint.
use super::{ActionBridge, RuntimeActionId};
use crate::ExtensionSession;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::OnceLock,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Permissions {
    programs: OnceLock<HashSet<PathBuf>>,
    usage: OnceLock<String>,
    pub(super) cancel: CancellationToken,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginGrant {
    plugin: PathBuf,
    commands: Vec<PathBuf>,
}

fn validate(grants: Vec<PluginGrant>) -> Result<HashMap<PathBuf, HashSet<PathBuf>>, String> {
    if grants.len() > 128 {
        return Err("too many exec grants".into());
    }
    let mut checked = HashMap::new();
    for grant in grants {
        if !grant.plugin.is_absolute() || grant.commands.is_empty() || grant.commands.len() > 64 {
            return Err("invalid exec grant".into());
        }
        let mut programs = HashSet::new();
        for program in grant.commands {
            let program = crate::grant_path::identity(&program);
            if !program.is_absolute()
                || program.to_str().is_none_or(|name| name.len() > 4096)
                || program.canonicalize().ok().as_ref() != Some(&program)
                || !program.is_file()
                || !programs.insert(program)
            {
                return Err("exec grants require unique canonical executable paths".into());
            }
        }
        if checked
            .insert(crate::grant_path::identity(&grant.plugin), programs)
            .is_some()
        {
            return Err("duplicate plugin exec grant".into());
        }
    }
    Ok(checked)
}

impl ExtensionSession {
    /// Validate the complete policy before publishing it. Only the canonical
    /// path captured when loading the library can match a user grant.
    pub fn activate_plugin_exec(&self, grants: Vec<PluginGrant>) -> Result<(), String> {
        let checked = validate(grants)?;
        for (path, bridge) in self.routable_plugins() {
            if let Some(programs) = checked.get(path) {
                bridge
                    .privileged
                    .programs
                    .set(programs.clone())
                    .map_err(|_| "exec policy already installed")?;
            }
        }
        Ok(())
    }

    /// Grant independent metering to explicitly named native plugins only.
    pub fn activate_plugin_usage(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        let mut seen = HashSet::new();
        if paths.len() > 128
            || paths
                .iter()
                .any(|p| !p.is_absolute() || !seen.insert(crate::grant_path::identity(p)))
        {
            return Err("expected unique absolute plugin paths".into());
        }
        for (path, bridge) in self.routable_plugins() {
            if seen.contains(path) {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or("invalid plugin name")?;
                bridge
                    .privileged
                    .usage
                    .set(name.to_owned())
                    .map_err(|_| "usage policy already installed")?;
            }
        }
        Ok(())
    }
}

impl ActionBridge {
    pub(super) async fn privileged_action(
        &self,
        action: RuntimeActionId,
        mut args: Value,
    ) -> Result<Value, String> {
        let permissions = &self.privileged;
        if !self.is_active()
            || permissions.cancel.is_cancelled()
            || self.is_independent_invocation()
        {
            return Err("plugin retired".into());
        }
        match action {
            RuntimeActionId::GetSettings => self.host.get_settings(args).await,
            RuntimeActionId::GetCapabilities => {
                let mut value = self.host.get_capabilities(args).await?;
                value["execGranted"] = json!(permissions.programs.get().is_some());
                value["appendUsageGranted"] = json!(permissions.usage.get().is_some());
                Ok(value)
            }
            RuntimeActionId::AppendUsage => {
                let plugin = permissions
                    .usage
                    .get()
                    .ok_or("plugin usage is not authorized")?;
                let fields = args.as_object_mut().ok_or("invalid usage envelope")?;
                if [
                    "plugin",
                    "toolCallId",
                    "parentToolCallId",
                    "rootToolCallId",
                    "rootToolName",
                ]
                .iter()
                .any(|key| fields.contains_key(*key))
                {
                    return Err("reserved plugin usage identity".into());
                }
                fields.insert("plugin".into(), json!(plugin));
                if let Some(invocation) = &self.invocation {
                    if invocation.signal.is_cancelled() {
                        return Err("usage invocation cancelled".into());
                    }
                    if let Some(id) = &invocation.tool_call_id {
                        fields.insert("toolCallId".into(), json!(id));
                    }
                    if let Some(parent) = &invocation.parent {
                        fields.insert("parentToolCallId".into(), json!(parent.parent_id));
                        fields.insert("rootToolCallId".into(), json!(parent.root_id));
                        fields.insert("rootToolName".into(), json!(parent.root_name));
                    }
                }
                self.host.append_usage(args).await
            }
            RuntimeActionId::Exec => {
                let command = args["command"].as_str().ok_or("missing executable")?;
                let requested = std::path::Path::new(command);
                let command = permissions
                    .programs
                    .get()
                    .and_then(|paths| {
                        paths
                            .iter()
                            .find(|allowed| crate::grant_path::matches(allowed, requested))
                    })
                    .ok_or("host exec is not authorized for this plugin")?;
                // Approval and spawning always use the exact path from the grant.
                args["command"] = json!(command);
                let cancel = permissions.cancel.child_token();
                let invocation = self
                    .invocation
                    .as_ref()
                    .map(|i| i.signal.clone())
                    .unwrap_or_default();
                let run = self.host.exec(args, cancel.clone());
                tokio::pin!(run);
                tokio::select! {
                    biased;
                    _=invocation.cancelled()=>{cancel.cancel();run.await},
                    result=&mut run=>result,
                }
            }
            _ => Err("unsupported plugin action".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::runtime_tests::Host;
    use std::sync::Arc;

    #[tokio::test]
    async fn privilege_is_per_registration_and_retirement_cancels_invocations() {
        let root = ActionBridge::new(tokio::runtime::Handle::current(), Arc::new(Host::default()));
        let first = root.for_plugin("same");
        let second = root.for_plugin("same");
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        first
            .privileged
            .programs
            .set([exe.clone()].into_iter().collect())
            .unwrap();
        first.privileged.usage.set("first".into()).unwrap();
        let invocation = first.for_invocation(false, Default::default());
        let child = first.for_invocation(true, Default::default());
        assert!(Arc::ptr_eq(&invocation.privileged, &first.privileged));
        assert!(second.privileged.programs.get().is_none());
        assert!(second.privileged.usage.get().is_none());
        for key in [
            "toolCallId",
            "parentToolCallId",
            "rootToolCallId",
            "rootToolName",
        ] {
            let mut forged = json!({});
            forged[key] = json!("forged");
            assert!(invocation
                .privileged_action(RuntimeActionId::AppendUsage, forged)
                .await
                .unwrap_err()
                .contains("reserved"));
        }
        let args = json!({"command":exe,"args":[]});
        assert!(second
            .privileged_action(RuntimeActionId::Exec, args.clone())
            .await
            .unwrap_err()
            .contains("not authorized"));
        assert!(child
            .privileged_action(RuntimeActionId::Exec, args.clone())
            .await
            .unwrap_err()
            .contains("retired"));
        assert!(invocation
            .privileged_action(RuntimeActionId::AppendUsage, json!({"plugin":"second"}))
            .await
            .unwrap_err()
            .contains("reserved"));
        first.retire_live_tools();
        assert!(invocation.privileged.cancel.is_cancelled());
        assert!(!second.privileged.cancel.is_cancelled());
        assert!(invocation
            .privileged_action(RuntimeActionId::Exec, args)
            .await
            .unwrap_err()
            .contains("retired"));
    }
}
