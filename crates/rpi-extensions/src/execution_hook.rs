//! Opt-in execution decisions. Legacy lifecycle handlers remain advisory.
use crate::{registry::JsonTransformHandler, PluginKeepalive, RegistrySnapshot};
use rpi_plugin_sdk::{
    callbacks::OwnedString, BeforeAgentStartFn, FreeStringFn, StbString, StbStringRef,
};
use serde_json::{json, Value};
use std::{ffi::c_void, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

mod tool_hooks;
pub(crate) use tool_hooks::ToolRoutes;
pub(crate) use tool_hooks::{BoundaryGrants, MessageEditGrants, OutcomeGrants, ToolHook};
pub use tool_hooks::{
    ContinuationGrant, ContinuationPolicy, LoadoutGrant, ToolDiscoveryGrant, ToolOutcomeGrant,
};

fn source_name(kind: &str) -> Option<&str> {
    kind.strip_prefix("context_source:").filter(|s| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    })
}

fn matches_kind(name: &str, kind: &str) -> bool {
    name == kind || (kind == "context_source" && source_name(name).is_some())
}

pub(crate) extern "C" fn register(
    kind: StbStringRef,
    handler: BeforeAgentStartFn,
    plugin_free_string: FreeStringFn,
    user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(2, || {
        if kind.len > 64 {
            return 2;
        }
        // SAFETY: registration lends a valid UTF-8 name for this call.
        let kind = unsafe { kind.as_str() };
        if matches!(
            kind,
            "prepare_arguments"
                | "reaches_tools"
                | "prepare_loadout"
                | "tool_outcome"
                | "message_end_input"
                | "message_end_edit"
                | "agent_before_settle"
        ) {
            return tool_hooks::register(
                kind,
                JsonTransformHandler {
                    handler,
                    plugin_free_string,
                    user_data,
                },
            );
        }
        if !matches!(
            kind,
            "before_input"
                | "before_tool_call"
                | "before_user_bash"
                | "before_session_switch"
                | "before_session_fork"
                | "before_session_tree"
                | "before_compact"
                | "before_provider_request"
                | "transform_context"
                | "custom_compaction"
        ) && source_name(kind).is_none()
        {
            return 2;
        }
        super::with_current_api(|api| {
            api.with_registry(|r| {
                r.execution_hooks.push((
                    kind.into(),
                    JsonTransformHandler {
                        handler,
                        plugin_free_string,
                        user_data,
                    },
                ));
            })
        })
        .flatten()
        .map_or(-1, |_| 0)
    })
}

impl RegistrySnapshot {
    /// Registration order is significant. Inventory never invokes foreign code.
    pub fn context_inventory(&self) -> Value {
        let sources = self
            .execution_hooks
            .iter()
            .filter_map(|(name, _)| source_name(name))
            .collect::<Vec<_>>();
        let count = |kind: &str| {
            self.execution_hooks
                .iter()
                .filter(|(name, _)| name == kind)
                .count()
        };
        json!({"sources":sources,"transformers":count("transform_context"),"compactionHandlers":count("custom_compaction")})
    }

    pub fn has_execution_hook(&self, kind: &str) -> bool {
        match kind {
            "prepare_arguments" => self.tool_hooks.iter().any(|h| h.kind == kind),
            "prepare_loadout" => {
                self.is_active() && self.loadout_grants.get().is_some_and(ToolRoutes::active)
            }
            "reaches_tools" => {
                self.is_active() && self.discovery_grants.get().is_some_and(ToolRoutes::active)
            }
            "tool_outcome" => self.outcome_grants.get().is_some_and(|g| !g.is_empty()),
            "agent_before_settle" => {
                self.is_active()
                    && self
                        .boundary_grants
                        .get()
                        .is_some_and(BoundaryGrants::active)
            }
            "message_end_input" | "message_end_edit" => {
                self.is_active()
                    && self
                        .message_edit_grants(kind)
                        .is_some_and(|g| !g.is_empty())
            }
            _ => self
                .execution_hooks
                .iter()
                .any(|(name, _)| matches_kind(name, kind)),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Decision {
    Continue {},
    Block { reason: String },
    Replace { value: Value },
    Handled { value: String },
}

fn invoke(handler: JsonTransformHandler, input: &str) -> Result<Decision, String> {
    let mut out = StbString::empty();
    let rc = (handler.handler)(StbStringRef::from_str(input), &mut out, handler.user_data);
    let len = out.len;
    // SAFETY: the producer transfers its buffer even when returning an error.
    let out = unsafe { OwnedString::from_raw(out, Some(handler.plugin_free_string)) };
    if rc != 0 || len > 256 * 1024 {
        return Err("execution hook failed or exceeded the output limit".into());
    }
    let std::borrow::Cow::Borrowed(text) = out.as_str_lossy() else {
        return Err("invalid execution hook encoding".into());
    };
    if !text.is_empty()
        && text
            .trim()
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .is_some_and(|s| s.trim().is_empty())
    {
        return Ok(Decision::Continue {});
    }
    serde_json::from_str(text).map_err(|_| "invalid execution hook response".into())
}

pub(crate) async fn apply(
    snapshot: Arc<RegistrySnapshot>,
    keepalive: Arc<PluginKeepalive>,
    kind: &'static str,
    mut event: Value,
    signal: CancellationToken,
) -> Result<Option<Value>, String> {
    if !snapshot.has_execution_hook(kind) {
        return Ok(None);
    }
    if !event.is_object() {
        return Err("invalid operation payload".into());
    }
    if !tool_hooks::matches(&snapshot, kind, &event) {
        return Ok(None);
    }
    if kind == "reaches_tools" {
        if let Some(grants) = snapshot.discovery_grants.get() {
            grants.capture();
        }
    }
    event["kind"] = json!(kind);
    let cancel = signal.child_token();
    let worker_cancel = cancel.clone();
    let _cancel = cancel.drop_guard();
    // Capture the caller's binding before waiting. A later session must never
    // inherit an operation queued by an earlier one.
    let binding = if kind == "agent_before_settle" {
        snapshot
            .boundary_grants
            .get()
            .and_then(BoundaryGrants::binding)
    } else {
        tool_hooks::binding(&snapshot, kind)
    };
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
    run_worker(&SLOTS, &signal, Duration::from_secs(10), move || {
        let _keepalive = keepalive;
        if kind == "agent_before_settle" {
            return snapshot
                .boundary_grants
                .get()
                .ok_or("settlement policy unavailable")?
                .apply(&snapshot, &worker_cancel, event, binding);
        }
        if matches!(
            kind,
            "prepare_arguments"
                | "reaches_tools"
                | "prepare_loadout"
                | "tool_outcome"
                | "message_end_input"
                | "message_end_edit"
        ) {
            return tool_hooks::apply(&snapshot, &worker_cancel, kind, event, binding);
        }
        let mut changed = false;
        let mut contributions = Vec::new();
        let mut total = 0usize;
        for (name, handler) in snapshot
            .execution_hooks
            .iter()
            .filter(|(name, _)| matches_kind(name, kind))
        {
            if worker_cancel.is_cancelled() || !snapshot.is_active() {
                return Err("execution hook retired".into());
            }
            if let Some(source) = source_name(name) {
                event["source"] = json!(source);
            }
            let input = event.to_string();
            if input.len() > 4 * 1024 * 1024 {
                return Err("execution hook input exceeds 4 MiB".into());
            }
            match invoke(*handler, &input)? {
                Decision::Continue {} => (),
                Decision::Block { reason } => {
                    return Err(if reason.trim().is_empty() {
                        "operation blocked by extension".into()
                    } else {
                        reason.chars().take(2048).collect()
                    })
                }
                Decision::Handled { value } => {
                    if kind == "context_source" {
                        total = total.saturating_add(value.len());
                        if total > 256 * 1024
                            || value.trim().is_empty()
                            || contributions.len() >= 128
                        {
                            return Err("invalid or oversized context contribution".into());
                        }
                        contributions.push(Value::String(value));
                        continue;
                    }
                    if !matches!(kind, "before_user_bash" | "custom_compaction") {
                        return Err(format!("unsupported handled response for {kind}"));
                    }
                    event["value"] = Value::String(value);
                    changed = true;
                    break;
                }
                Decision::Replace { value } => {
                    if !matches!(
                        (kind, &value),
                        ("before_input", Value::String(_))
                            | ("before_tool_call" | "transform_context", Value::Object(_))
                    ) {
                        return Err(format!("unsupported replacement for {kind}"));
                    }
                    event["value"] = value;
                    changed = true;
                }
            }
        }
        if !snapshot.is_active() || worker_cancel.is_cancelled() {
            return Err("execution hook retired".into());
        }
        if !contributions.is_empty() {
            return Ok(Some(Value::Array(contributions)));
        }
        Ok(changed.then(|| event["value"].take()))
    })
    .await
}

async fn run_worker<T: Send + 'static>(
    slots: &'static tokio::sync::Semaphore,
    signal: &CancellationToken,
    budget: Duration,
    worker: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let deadline = tokio::time::Instant::now() + budget;
    tokio::select! {
        biased;
        _ = signal.cancelled() => Err("execution hook cancelled".into()),
        _ = tokio::time::sleep_until(deadline) => Err("execution hook timed out".into()),
        result = async {
            let slot = slots.acquire().await.map_err(|_| "execution hook capacity closed")?;
            // A native callback cannot be forcibly interrupted. Only the actual
            // blocking worker may release capacity after cancellation or timeout.
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                if tokio::time::Instant::now() >= deadline {
                    return Err("execution hook timed out".into());
                }
                worker()
            }).await.map_err(|_| "execution hook worker failed")?
        } => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ExtensionRegistry;
    rpi_plugin_sdk::string_handler! {fn rewrite(input,out,_data){
        let value:Value=serde_json::from_str(input).unwrap();
        let next=match value["value"].as_str(){
            Some("bad")=>"{\"action\":\"continue\",\"extra\":1}".to_owned(),
            Some("ignore")=>"{ }".to_owned(),
            Some("empty")=>String::new(),
            Some("huge")=>"x".repeat(256*1024+1),
            Some("handled")=>json!({"action":"handled","value":"done"}).to_string(),
            Some("stop")=>json!({"action":"block","reason":"denied"}).to_string(),
            Some(value)=>json!({"action":"replace","value":format!("{value}+1")}).to_string(),
            None=>return 1,
        };
        i32::from(!out.write(next))
    }}
    fn registry() -> ExtensionRegistry {
        let mut registry = ExtensionRegistry::new();
        registry.execution_hooks.push((
            "before_input".into(),
            JsonTransformHandler {
                handler: rewrite,
                plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                user_data: std::ptr::null_mut(),
            },
        ));
        registry
    }
    #[tokio::test]
    async fn chain_rejects_bad_payloads_and_never_reuses_retired_callbacks() {
        let mut r = registry();
        r.absorb(registry());
        assert_eq!(
            r.registration_inventory().execution_hooks,
            ["before_input", "before_input"]
        );
        let snapshot = Arc::new(r.snapshot());
        let call = |v: &str, cancel| {
            apply(
                snapshot.clone(),
                PluginKeepalive::empty(),
                "before_input",
                json!({"value":v}),
                cancel,
            )
        };
        assert_eq!(
            call("x", Default::default()).await.unwrap(),
            Some(json!("x+1+1"))
        );
        assert_eq!(call("ignore", Default::default()).await.unwrap(), None);
        assert_eq!(
            call("stop", Default::default()).await.unwrap_err(),
            "denied"
        );
        for v in ["bad", "empty", "huge", "handled"] {
            assert!(call(v, Default::default()).await.is_err(), "{v}");
        }
        let token = CancellationToken::new();
        token.cancel();
        assert!(call("x", token).await.unwrap_err().contains("cancelled"));
        r.invalidate();
        assert!(call("x", Default::default())
            .await
            .unwrap_err()
            .contains("retired"));
    }

    #[tokio::test]
    async fn burst_waits_for_capacity_without_failing_or_running_early() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
        let held = SLOTS.acquire_many(32).await.unwrap();
        let signal = CancellationToken::new();
        let calls = futures::future::join_all(
            (0..40).map(|n| run_worker(&SLOTS, &signal, Duration::from_secs(10), move || Ok(n))),
        );
        tokio::pin!(calls);
        assert!(futures::poll!(&mut calls).is_pending());
        drop(held);
        assert_eq!(
            calls
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            (0..40).collect::<Vec<_>>()
        );
        assert_eq!(SLOTS.available_permits(), 32);
    }

    #[tokio::test]
    async fn cancelled_or_expired_waiters_never_enter_a_callback() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let held = SLOTS.acquire().await.unwrap();
        let token = CancellationToken::new();
        let queued = run_worker(&SLOTS, &token, Duration::from_secs(10), || Ok(()));
        tokio::pin!(queued);
        assert!(futures::poll!(&mut queued).is_pending());
        token.cancel();
        assert_eq!(queued.await.unwrap_err(), "execution hook cancelled");
        let token = CancellationToken::new();
        let expired = run_worker(&SLOTS, &token, Duration::from_millis(10), || Ok(()));
        assert_eq!(expired.await.unwrap_err(), "execution hook timed out");
        drop(held);
        assert_eq!(SLOTS.available_permits(), 1);
    }

    #[tokio::test]
    async fn cancelled_native_worker_keeps_permit_until_real_return() {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let token = CancellationToken::new();
        let running = run_worker(&SLOTS, &token, Duration::from_secs(10), move || {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        });
        tokio::pin!(running);
        tokio::select! {
            result = &mut running => panic!("worker finished early: {result:?}"),
            started = started => started.unwrap(),
        }
        token.cancel();
        assert_eq!(running.await.unwrap_err(), "execution hook cancelled");
        assert_eq!(SLOTS.available_permits(), 0);
        release.send(()).unwrap();
        let _slot = tokio::time::timeout(Duration::from_secs(5), SLOTS.acquire())
            .await
            .unwrap()
            .unwrap();
    }
}
