//! Opt-in execution decisions. Legacy lifecycle handlers remain advisory.
use crate::{registry::JsonTransformHandler, PluginKeepalive, RegistrySnapshot};
use rpi_plugin_sdk::{
    callbacks::OwnedString, BeforeAgentStartFn, FreeStringFn, StbString, StbStringRef,
};
use serde_json::{json, Value};
use std::{ffi::c_void, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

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
        ) {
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
    pub fn has_execution_hook(&self, kind: &str) -> bool {
        self.execution_hooks.iter().any(|(name, _)| name == kind)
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
    event["kind"] = json!(kind);
    let cancel = signal.child_token();
    let worker_cancel = cancel.clone();
    let _cancel = cancel.drop_guard();
    // A native callback cannot be forcibly interrupted. A timed-out worker
    // holds its slot and library until it actually exits.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
    let slot = SLOTS
        .try_acquire()
        .map_err(|_| "execution hook capacity exhausted")?;
    let task = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let _keepalive = keepalive;
        let mut changed = false;
        for (_, handler) in snapshot
            .execution_hooks
            .iter()
            .filter(|(name, _)| name == kind)
        {
            if worker_cancel.is_cancelled() || !snapshot.is_active() {
                return Err("execution hook retired".into());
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
                    if kind != "before_user_bash" {
                        return Err(format!("unsupported handled response for {kind}"));
                    }
                    event["value"] = Value::String(value);
                    changed = true;
                    break;
                }
                Decision::Replace { value } => {
                    if !matches!(
                        (kind, &value),
                        ("before_input", Value::String(_)) | ("before_tool_call", Value::Object(_))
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
        Ok(changed.then(|| event["value"].take()))
    });
    tokio::select! {
        biased;
        _=signal.cancelled()=>Err("execution hook cancelled".into()),
        result=tokio::time::timeout(Duration::from_secs(10),task)=>result.map_err(|_|"execution hook timed out")?.map_err(|_|"execution hook worker failed")?,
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
}
