//! Pending publications share the same lock, lifetime and session as their live callbacks.
use super::*;
use rpi_agent::tool_program::{PendingNamespace, Publication};
use rpi_plugin_sdk::RuntimeActionId;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Registry {
    entries: BTreeMap<(u64, String), PendingNamespace>,
}
impl Registry {
    pub(super) fn install(&mut self, owners: &HashSet<u64>) {
        self.entries.retain(|(owner, _), _| owners.contains(owner));
    }
    pub(super) fn retire(&mut self, owner: u64) {
        self.entries.retain(|(id, _), _| *id != owner);
    }
}
impl LiveToolTable {
    pub(crate) fn pending_action(
        &self,
        owner: u64,
        action: RuntimeActionId,
        args: Value,
    ) -> Result<Value, String> {
        let fields = args.as_object().ok_or("expected namespace action object")?;
        let valid = match action {
            RuntimeActionId::RegisterPendingNamespace => {
                fields.len() == 1 && fields.contains_key("namespace")
            }
            RuntimeActionId::SettlePendingNamespace => {
                fields
                    .keys()
                    .all(|k| matches!(k.as_str(), "name" | "generation" | "status" | "error"))
                    && fields.get("error").is_none_or(Value::is_string)
            }
            RuntimeActionId::GetPendingNamespaces => fields.is_empty(),
            _ => false,
        };
        if !valid {
            return Err("invalid namespace action fields".into());
        }
        let mut state = self
            .inner
            .lock()
            .map_err(|_| "pending registry unavailable")?;
        // Before install a registration may declare intent, never publish callbacks.
        if state.sealed
            || (state.active.is_some() && (!state.is_active() || !state.owners.contains(&owner)))
        {
            return Err("stale registration".into());
        }
        match action {
            RuntimeActionId::RegisterPendingNamespace => {
                let namespace: rpi_agent::ToolNamespace =
                    serde_json::from_value(args["namespace"].clone())
                        .map_err(|_| "invalid namespace")?;
                namespace.validate()?;
                let key = (owner, namespace.name.clone());
                let registry = &mut state.pending;
                if registry.entries.len() >= MAX_LIVE_TOOLS && !registry.entries.contains_key(&key)
                {
                    let retired = registry
                        .entries
                        .iter()
                        .filter(|(_, e)| e.publication != Publication::Connecting)
                        .min_by_key(|(_, e)| e.generation)
                        .map(|(k, _)| k.clone())
                        .ok_or("pending namespace capacity reached")?;
                    registry.entries.remove(&retired);
                }
                // CodeMode transports generations as JS numbers. Never reuse one
                // across sessions or a reload, even for an identically named tool.
                static LAST: AtomicU64 = AtomicU64::new(0);
                #[allow(deprecated)] // Rust 1.88
                let generation = LAST
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        (n < (1 << 53) - 1).then_some(n + 1)
                    })
                    .map_err(|_| "pending generation exhausted")?
                    + 1;
                let result = json!({"namespace":namespace.name,"status":"connecting","generation":generation});
                registry.entries.insert(
                    key,
                    PendingNamespace {
                        owner,
                        generation,
                        namespace,
                        publication: Publication::Connecting,
                    },
                );
                Ok(result)
            }
            RuntimeActionId::SettlePendingNamespace => {
                let name = args["name"].as_str().ok_or("name required")?;
                let publication = match args["status"].as_str() {
                    Some("ready") => Publication::Ready(
                        state
                            .entries
                            .iter()
                            .filter(|e| {
                                e.tool
                                    .tool
                                    .name
                                    .strip_prefix(name)
                                    .is_some_and(|s| s.starts_with("__") && s.len() > 2)
                                    && e.owner == owner
                                    && e.metadata.default_active
                                    && matches!(
                                        e.metadata.exposure,
                                        rpi_agent::LiveToolExposure::Direct
                                            | rpi_agent::LiveToolExposure::CodeMode
                                    )
                                    && e.tool
                                        .contract
                                        .namespace
                                        .as_ref()
                                        .is_some_and(|n| n.name == name)
                            })
                            .map(|e| e.token)
                            .collect(),
                    ),
                    Some("failed") => Publication::Failed,
                    _ => return Err("invalid settlement".into()),
                };
                let entry = state
                    .pending
                    .entries
                    .get_mut(&(owner, name.to_owned()))
                    .ok_or("unknown pending namespace")?;
                if args["generation"].as_u64() != Some(entry.generation)
                    || entry.publication != Publication::Connecting
                {
                    return Err("stale pending generation".into());
                }
                entry.publication = publication;
                Ok(
                    json!({"namespace":entry.namespace.listing(),"generation":entry.generation,"status":args["status"]}),
                )
            }
            RuntimeActionId::GetPendingNamespaces => {
                let items: Vec<_> = state
                    .pending
                    .entries
                    .values()
                    .filter(|e| e.owner == owner && e.publication == Publication::Connecting)
                    .map(PendingNamespace::listing)
                    .collect();
                Ok(json!({"namespaces":items}))
            }
            _ => Err("unknown namespace action".into()),
        }
    }
    pub(crate) fn pending_snapshot(&self) -> Vec<PendingNamespace> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !state.is_active() || state.review.is_some() {
            return vec![];
        }
        state
            .pending
            .entries
            .values()
            .filter(|e| state.owners.contains(&e.owner))
            .cloned()
            .collect()
    }
}
