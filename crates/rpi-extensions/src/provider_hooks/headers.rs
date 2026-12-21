use super::ExtensionProviderHooks;
use http::header::{HeaderName, HeaderValue};
use rpi_ai::{provider::set_http_header, Model, SimpleStreamOptions, SimpleStreamOptionsPatch};
use rpi_plugin_sdk::{callbacks::OwnedString, StbString, StbStringRef};
use std::collections::BTreeMap;

type Changes = BTreeMap<String, Option<String>>;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderPatch {
    headers: Changes,
}

fn parse(text: &str) -> Option<Changes> {
    let patch: HeaderPatch = serde_json::from_str(text).ok()?;
    let mut normalized = Changes::new();
    for (key, value) in patch.headers {
        let name = HeaderName::from_bytes(key.as_bytes()).ok()?;
        if let Some(value) = &value {
            HeaderValue::from_str(value).ok()?;
        }
        if normalized.insert(name.to_string(), value).is_some() {
            return None;
        }
    }
    Some(normalized)
}

impl ExtensionProviderHooks {
    pub(super) fn transform_headers(
        &self,
        model: &Model,
        opts: &SimpleStreamOptions,
    ) -> Option<SimpleStreamOptionsPatch> {
        let handlers = self.snapshot.before_provider_headers();
        if handlers.is_empty() || !self.snapshot.is_active() {
            return None;
        }
        let mut current = model.headers.clone().unwrap_or_default();
        for (key, value) in opts.headers.iter().flatten() {
            set_http_header(&mut current, key, Some(value));
        }
        let mut event =
            serde_json::json!({"model":model.id,"provider":model.provider,"agentId":null});
        if let Some(identity) = &self.context {
            identity.decorate(&mut event);
        } else {
            event["sessionId"] = serde_json::json!(opts
                .session_id
                .clone()
                .or_else(|| std::env::var(rpi_plugin_sdk::SESSION_ID_ENV).ok()));
        }
        let mut changes = Changes::new();
        for h in handlers {
            if !self.snapshot.is_active() {
                return None;
            }
            event["headers"] = serde_json::json!(current);
            let input = event.to_string();
            let mut out = StbString::empty();
            let rc = (h.handler)(StbStringRef::from_str(&input), &mut out, h.user_data);
            let size = out.len;
            // SAFETY: the handler transfers ownership to the host even on error.
            // Its registered deallocator remains mapped through our keepalive.
            let out = unsafe { OwnedString::from_raw(out, Some(h.plugin_free_string)) };
            if rc != 0 || size == 0 || size > 64 * 1024 {
                continue;
            }
            let std::borrow::Cow::Borrowed(text) = out.as_str_lossy() else {
                continue;
            };
            let Some(patch) = parse(text) else {
                tracing::warn!("ignored invalid provider header patch");
                continue;
            };
            for (key, value) in patch {
                set_http_header(&mut current, &key, value.as_deref());
                changes.insert(key, value);
            }
        }
        (!changes.is_empty() && self.snapshot.is_active()).then_some(SimpleStreamOptionsPatch {
            headers: Some(changes),
            ..Default::default()
        })
    }
}
