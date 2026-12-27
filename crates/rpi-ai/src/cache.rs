//! Non-secret cache capability projection and request shaping for generic protocols.
use crate::{Api, CacheRetention, Model, StreamingProtocolCompat};
use serde::{Deserialize, Serialize};
#[cfg(feature = "providers")]
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptCacheKeyMode {
    #[default]
    Auto,
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheCapabilities {
    pub prompt_cache_key: bool,
    pub long_retention: bool,
    pub explicit_mode: bool,
    pub cache_control_on_tools: bool,
}
impl Model {
    pub fn cache_capabilities(&self, retention: CacheRetention) -> CacheCapabilities {
        let mut caps = CacheCapabilities::default();
        let key_mode = match self.api {
            Api::OpenaiResponses => {
                let compat = match &self.compat {
                    Some(StreamingProtocolCompat::OpenaiResponses(c)) => Some(c),
                    _ => None,
                };
                caps.long_retention = compat
                    .and_then(|c| c.supports_long_cache_retention)
                    .unwrap_or(true);
                caps.explicit_mode = compat
                    .and_then(|c| c.supports_explicit_prompt_cache_mode)
                    .unwrap_or(false);
                compat
                    .and_then(|c| c.prompt_cache_key_mode)
                    .unwrap_or_default()
            }
            Api::OpenaiCompletions => {
                let compat = match &self.compat {
                    Some(StreamingProtocolCompat::OpenaiCompletions(c)) => Some(c),
                    _ => None,
                };
                let first_party = url::Url::parse(&self.base_url).is_ok_and(|u| {
                    u.scheme() == "https"
                        && u.host_str() == Some("api.openai.com")
                        && u.port_or_known_default() == Some(443)
                        && u.username().is_empty()
                        && u.password().is_none()
                });
                caps.long_retention = compat
                    .and_then(|c| c.supports_long_cache_retention)
                    .unwrap_or(first_party);
                match compat
                    .and_then(|c| c.prompt_cache_key_mode)
                    .unwrap_or_default()
                {
                    PromptCacheKeyMode::Auto
                        if !first_party
                            && !(retention == CacheRetention::Long && caps.long_retention) =>
                    {
                        PromptCacheKeyMode::Disabled
                    }
                    mode => mode,
                }
            }
            Api::AnthropicMessages => {
                let compat = self
                    .compat
                    .as_ref()
                    .and_then(StreamingProtocolCompat::as_anthropic);
                caps.long_retention = compat.is_none_or(|c| c.long_cache_retention());
                caps.cache_control_on_tools = compat.is_none_or(|c| c.cache_control_on_tools());
                PromptCacheKeyMode::Disabled
            }
            _ => PromptCacheKeyMode::Disabled,
        };
        caps.prompt_cache_key = key_mode != PromptCacheKeyMode::Disabled;
        caps
    }
}

#[cfg(feature = "providers")]
pub(crate) fn apply(
    model: &Model,
    opts: &crate::SimpleStreamOptions,
    body: &mut serde_json::Map<String, Value>,
) {
    let caps = model.cache_capabilities(opts.cache_retention);
    // These three fields are owned by the session policy. Do not allow stale
    // sampling parameters to re-enable caching or select a different tier.
    body.remove("prompt_cache_key");
    body.remove("prompt_cache_retention");
    body.remove("prompt_cache_options");
    if opts.cache_retention == CacheRetention::None {
        if caps.explicit_mode {
            body.insert("prompt_cache_options".into(), json!({"mode":"explicit"}));
        }
        return;
    }
    if let Some(key) = opts
        .session_id
        .as_ref()
        .filter(|key| caps.prompt_cache_key && !key.is_empty())
    {
        body.insert(
            "prompt_cache_key".into(),
            Value::String(key.chars().take(64).collect()),
        );
    }
    if opts.cache_retention == CacheRetention::Long && caps.long_retention {
        if caps.explicit_mode {
            body.insert("prompt_cache_options".into(), json!({"ttl":"30m"}));
        } else {
            body.insert("prompt_cache_retention".into(), json!("24h"));
        }
    }
}

#[cfg(all(test, feature = "providers"))]
mod tests {
    use super::*;
    use crate::model::{OpenaiCompletionsCompat, OpenaiResponsesCompat};
    fn wire(model: &Model, retention: CacheRetention) -> Value {
        let options = crate::SimpleStreamOptions {
            session_id: Some("目录".repeat(70)),
            cache_retention: retention,
            ..Default::default()
        };
        let mut body = serde_json::Map::new();
        apply(model, &options, &mut body);
        Value::Object(body)
    }
    #[test]
    fn responses_respects_disabled_keys_explicit_mode_and_long_tier() {
        let mut model = Model::new(
            "m",
            "M",
            Api::OpenaiResponses,
            "p",
            "http://example.invalid",
        );
        let short = wire(&model, CacheRetention::Short);
        assert_eq!(short["prompt_cache_key"], "目录".repeat(32));
        assert_eq!(wire(&model, CacheRetention::None), json!({}));
        assert_eq!(
            wire(&model, CacheRetention::Long)["prompt_cache_retention"],
            "24h"
        );
        for allowed in [false, true] {
            model.compat = Some(StreamingProtocolCompat::OpenaiResponses(
                OpenaiResponsesCompat {
                    prompt_cache_key_mode: Some(PromptCacheKeyMode::Disabled),
                    supports_explicit_prompt_cache_mode: Some(true),
                    supports_long_cache_retention: Some(allowed),
                    ..Default::default()
                },
            ));
            assert_eq!(
                wire(&model, CacheRetention::None),
                json!({"prompt_cache_options":{"mode":"explicit"}})
            );
            assert_eq!(wire(&model, CacheRetention::Short), json!({}));
            assert_eq!(
                wire(&model, CacheRetention::Long),
                if allowed {
                    json!({"prompt_cache_options":{"ttl":"30m"}})
                } else {
                    json!({})
                }
            );
        }
    }
    #[test]
    fn compatible_chat_endpoints_do_not_receive_session_ids_by_default() {
        let mut model = Model::new(
            "m",
            "M",
            Api::OpenaiCompletions,
            "p",
            "https://api.openai.com.example.invalid/v1",
        );
        assert_eq!(wire(&model, CacheRetention::Long), json!({}));
        model.base_url = "https://example.invalid/api.openai.com".into();
        assert_eq!(wire(&model, CacheRetention::Short), json!({}));
        for url in [
            "http://api.openai.com/v1",
            "https://api.openai.com:8443/v1",
            "https://api.openai.com@example.invalid/v1",
            "https://user@api.openai.com/v1",
        ] {
            model.base_url = url.into();
            assert_eq!(wire(&model, CacheRetention::Short), json!({}), "{url}");
        }
        model.base_url = "https://api.openai.com/v1".into();
        assert!(wire(&model, CacheRetention::Short)["prompt_cache_key"].is_string());
        model.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
            OpenaiCompletionsCompat {
                prompt_cache_key_mode: Some(PromptCacheKeyMode::Disabled),
                supports_long_cache_retention: Some(false),
                ..Default::default()
            },
        ));
        assert_eq!(wire(&model, CacheRetention::Long), json!({}));
    }
    #[test]
    fn cache_policy_owns_wire_fields_even_without_a_session_key() {
        let model = Model::new(
            "m",
            "M",
            Api::OpenaiResponses,
            "p",
            "https://example.invalid",
        );
        for retention in [
            CacheRetention::None,
            CacheRetention::Short,
            CacheRetention::Long,
        ] {
            let opts = crate::SimpleStreamOptions {
                cache_retention: retention,
                session_id: None,
                ..Default::default()
            };
            let mut body = json!({"prompt_cache_key":"stale", "prompt_cache_retention":"24h", "prompt_cache_options":{"ttl":"30m"}, "temperature":1});
            apply(&model, &opts, body.as_object_mut().unwrap());
            let expected = if retention == CacheRetention::Long {
                json!({"temperature":1,"prompt_cache_retention":"24h"})
            } else {
                json!({"temperature":1})
            };
            assert_eq!(body, expected);
        }
    }
}
