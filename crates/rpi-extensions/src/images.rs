//! Image-generation providers registered by plugins.
//!
//! Mirrors the one-shot `ProviderRequestFn` bridge: a plugin callback receives a
//! JSON envelope and returns an `AssistantImages` JSON object. The host wraps it
//! as an `rpi_ai::images::ImagesApiProvider` so `generate_images` can dispatch to
//! the plugin API id.

use std::sync::Arc;

use rpi_ai::images::{
    AssistantImages, ImagesApi, ImagesApiProvider, ImagesContext, ImagesModel, ImagesOptions,
    ImagesStopReason,
};
use rpi_plugin_sdk::callbacks::OwnedString;
use rpi_plugin_sdk::{StbString, StbStringRef};
use tokio::runtime::Handle;

use crate::loader::{ExtensionSession, PluginKeepalive};
use crate::registry::{RegisteredImagesProvider, RegistrySnapshot};

/// A plugin image-generation API wrapped for host dispatch.
pub struct PluggableImagesProvider {
    record: RegisteredImagesProvider,
    snapshot: Arc<RegistrySnapshot>,
    keepalive: Arc<PluginKeepalive>,
    runtime: Handle,
}

impl PluggableImagesProvider {
    /// Build one bridge per registered image API. The runtime handle must be
    /// captured on the target runtime so the blocking plugin callback runs off
    /// the async workers.
    pub fn from_session(session: &ExtensionSession, runtime: Handle) -> Vec<Arc<Self>> {
        let Some(snapshot) = session.snapshot_arc() else {
            return Vec::new();
        };
        let keepalive = session.keepalive();
        snapshot
            .images_providers()
            .iter()
            .cloned()
            .map(|record| {
                Arc::new(Self {
                    record,
                    snapshot: Arc::clone(&snapshot),
                    keepalive: Arc::clone(&keepalive),
                    runtime: runtime.clone(),
                })
            })
            .collect()
    }

    /// Publish every session image provider into the process image API registry.
    /// A reload/new session replaces the same API id; stale snapshots reject
    /// future calls instead of driving unloaded code.
    pub fn register_all(session: &ExtensionSession, runtime: Handle) {
        for provider in Self::from_session(session, runtime) {
            let api = ImagesApi::from_id(&provider.record.api_style);
            let generate = Arc::new(move |model, context, options| {
                Box::pin(Arc::clone(&provider).generate(model, context, options))
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = AssistantImages> + Send + 'static>,
                    >
            });
            rpi_ai::images::register_images_api_provider(ImagesApiProvider { api, generate });
        }
    }

    fn api(&self) -> ImagesApi {
        ImagesApi::from_id(&self.record.api_style)
    }

    async fn generate(
        self: Arc<Self>,
        model: ImagesModel,
        context: ImagesContext,
        options: ImagesOptions,
    ) -> AssistantImages {
        if !self.snapshot.is_active() {
            return error_images(
                &model,
                "extensions provider registry is stale (session swapped/reloaded)",
            );
        }
        let request = serde_json::json!({
            "model": model,
            "context": context,
            "options": options,
        });
        let request_json = match serde_json::to_string(&request) {
            Ok(json) => json,
            Err(error) => {
                return error_images(&model, format!("serialize images request: {error}"))
            }
        };
        let record = self.record.clone();
        let keepalive = Arc::clone(&self.keepalive);
        let join = self.runtime.spawn_blocking(move || {
            let _keepalive = keepalive;
            run_images_request(&record, &request_json)
        });
        match join.await {
            Ok(Ok(mut result)) => {
                if result.api.as_str().is_empty() {
                    result.api = self.api();
                }
                if result.provider.is_empty() {
                    result.provider = model.provider.clone();
                }
                if result.model.is_empty() {
                    result.model = model.id.clone();
                }
                result
            }
            Ok(Err(error)) => error_images(&model, error),
            Err(error) => error_images(
                &model,
                format!("plugin images provider task failed: {error}"),
            ),
        }
    }
}

fn error_images(model: &ImagesModel, message: impl Into<String>) -> AssistantImages {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    AssistantImages {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        stop_reason: ImagesStopReason::Error,
        error_message: Some(message.into()),
        timestamp,
    }
}

fn run_images_request(
    record: &RegisteredImagesProvider,
    request_json: &str,
) -> Result<AssistantImages, String> {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let req = StbStringRef::from_str(request_json);
        let mut out = StbString::empty();
        let rc = (record.request_fn)(req, &mut out as *mut StbString, record.user_data);
        // SAFETY: the callback transfers its live output to the registered producer.
        let out = unsafe { OwnedString::from_raw(out, Some(record.plugin_free_string)) };
        if rc != 0 {
            return Err(format!(
                "plugin images provider {} returned error code {rc}",
                record.api_style
            ));
        }
        serde_json::from_str::<AssistantImages>(&out.as_str_lossy()).map_err(|error| {
            format!(
                "plugin images provider {} returned unparseable response: {error}",
                record.api_style
            )
        })
    }));
    match outcome {
        Ok(result) => result,
        Err(_) => Err(format!(
            "plugin images provider {} panicked during request",
            record.api_style
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ExtensionRegistry;

    rpi_plugin_sdk::string_handler! {
        fn ok_images_request(req, out, _ud) {
            let request: serde_json::Value = serde_json::from_str(req).unwrap();
            assert_eq!(request["model"]["id"], "img-1");
            assert_eq!(request["context"]["input"][0]["type"], "text");
            let response = AssistantImages {
                api: ImagesApi::Other("test-images".into()),
                provider: "pkg".into(),
                model: "img-1".into(),
                output: vec![rpi_ai::images::ImagesOutputContent::Text {
                    text: "ok".into(),
                }],
                response_id: Some("resp-1".into()),
                usage: None,
                stop_reason: ImagesStopReason::Stop,
                error_message: None,
                timestamp: 1,
            };
            let json = serde_json::to_string(&response).unwrap();
            i32::from(!out.write(json))
        }
    }

    rpi_plugin_sdk::string_handler! {
        fn failing_images_request(_req, _out, _ud) {
            7
        }
    }

    fn record(request_fn: rpi_plugin_sdk::ImagesRequestFn) -> RegisteredImagesProvider {
        RegisteredImagesProvider {
            api_style: "test-images".into(),
            request_fn,
            plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
            user_data: std::ptr::null_mut(),
        }
    }

    #[test]
    fn image_request_round_trips_json_and_maps_failures() {
        let request = serde_json::json!({
            "model": ImagesModel {
                id: "img-1".into(),
                api: ImagesApi::Other("test-images".into()),
                provider: "pkg".into(),
                base_url: "https://example.test/v1".into(),
                output: vec![rpi_ai::images::ImagesOutputModality::Image],
                headers: None,
                cost: rpi_ai::types::ModelCost::default(),
            },
            "context": ImagesContext::text("draw"),
            "options": ImagesOptions::default(),
        });
        let result = run_images_request(&record(ok_images_request), &request.to_string()).unwrap();
        assert_eq!(result.model, "img-1");
        assert_eq!(result.response_id.as_deref(), Some("resp-1"));
        assert!(matches!(
            result.output[0],
            rpi_ai::images::ImagesOutputContent::Text { .. }
        ));
        let error = run_images_request(&record(failing_images_request), "{}").unwrap_err();
        assert!(error.contains("returned error code 7"));
    }

    #[test]
    fn image_provider_registry_is_first_wins_and_absorb_skips_duplicates() {
        let first = record(ok_images_request);
        let mut registry = ExtensionRegistry::new();
        assert!(!registry.register_images_provider(first));
        assert!(registry.register_images_provider(record(failing_images_request)));
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.images_providers().len(), 1);
        let mut owner = ExtensionRegistry::new();
        owner.register_images_provider(record(ok_images_request));
        let mut second = ExtensionRegistry::new();
        second.register_images_provider(record(failing_images_request));
        owner.absorb(second);
        assert_eq!(owner.snapshot().images_providers().len(), 1);
    }
}
