//! Explicit session-local dispatch for one-shot native image providers.
use crate::{registry::RegisteredImagesProvider, ExtensionSession};
use rpi_ai::images::{
    AssistantImages, ImagesContext, ImagesModel, ImagesOptions, ImagesStopReason,
};
use rpi_plugin_sdk::callbacks::OwnedString;
use rpi_plugin_sdk::{StbString, StbStringRef};

impl ExtensionSession {
    /// Invoke an image API explicitly selected by the caller in this session.
    /// Only pass credentials intended for this plugin. Built-ins and other
    /// sessions are never consulted, registered or replaced by this call.
    pub async fn generate_plugin_images(
        &self,
        model: ImagesModel,
        context: ImagesContext,
        options: ImagesOptions,
    ) -> AssistantImages {
        let Some(snapshot) = self.snapshot_arc().filter(|s| s.is_active()) else {
            return error_images(&model, "image provider unavailable");
        };
        let Some(record) = snapshot
            .images_providers()
            .iter()
            .find(|p| p.api_style == model.api.as_str())
            .cloned()
        else {
            return error_images(&model, "image provider not registered in this session");
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return error_images(&model, "image provider requires a Tokio runtime");
        };
        let timeout = std::time::Duration::from_millis(
            options.timeout_ms.unwrap_or(120_000).clamp(1, 600_000),
        );
        let request = Request {
            model: &model,
            context: &context,
            options: &options,
        };
        if rpi_ai::request_budget::json_bytes(&request)
            > rpi_ai::request_budget::max_request_bytes()
        {
            return error_images(&model, "image request exceeds byte budget");
        }
        let Ok(request_json) = serde_json::to_string(&request) else {
            return error_images(&model, "invalid image request");
        };
        // Keep the library and permit until native work actually returns, even
        // if the caller times out or drops the future.
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
        let worker_snapshot = snapshot.clone();
        let keepalive = self.keepalive();
        let deadline = tokio::time::Instant::now() + timeout;
        let result = tokio::time::timeout_at(deadline, async move {
            let permit = SLOTS
                .acquire()
                .await
                .map_err(|_| "image callback capacity closed")?;
            runtime
                .spawn_blocking(move || {
                    let _guard = (keepalive, permit);
                    if !worker_snapshot.is_active() || tokio::time::Instant::now() >= deadline {
                        return Err("image callback retired".to_string());
                    }
                    run_images_request(&record, &request_json)
                })
                .await
                .map_err(|_| "image callback worker failed".to_string())?
        })
        .await;
        if !snapshot.is_active() {
            return error_images(&model, "image callback retired");
        }
        match result {
            Ok(Ok(result))
                if result.api == model.api
                    && result.provider == model.provider
                    && result.model == model.id =>
            {
                result
            }
            Ok(Ok(_)) => error_images(&model, "image callback identity mismatch"),
            Ok(Err(error)) => error_images(&model, error),
            Err(_) => error_images(&model, "image callback timed out"),
        }
    }
}

#[derive(serde::Serialize)]
struct Request<'a> {
    model: &'a ImagesModel,
    context: &'a ImagesContext,
    options: &'a ImagesOptions,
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
        let bytes = out.len;
        // SAFETY: the callback transfers its live output to the registered producer.
        let out = unsafe { OwnedString::from_raw(out, Some(record.plugin_free_string)) };
        if rc != 0 {
            return Err(format!(
                "plugin images provider {} returned error code {rc}",
                record.api_style
            ));
        }
        if bytes > rpi_ai::request_budget::max_request_bytes() {
            return Err("image result exceeds byte budget".into());
        }
        let std::borrow::Cow::Borrowed(text) = out.as_str_lossy() else {
            return Err("invalid image response encoding".into());
        };
        serde_json::from_str::<AssistantImages>(text).map_err(|error| {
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
    use crate::{registry::ExtensionRegistry, PluginKeepalive};
    use rpi_ai::images::ImagesApi;
    use std::sync::Arc;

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

    #[tokio::test]
    async fn identical_image_apis_are_local_to_each_session_and_retire_on_reload() {
        fn session(f: rpi_plugin_sdk::ImagesRequestFn) -> ExtensionSession {
            let mut registry = ExtensionRegistry::new();
            registry.register_images_provider(record(f));
            assert_eq!(
                registry.registration_inventory().image_providers,
                ["test-images"]
            );
            ExtensionSession::from_parts(
                Arc::new(registry.snapshot()),
                PluginKeepalive::empty(),
                vec![],
                None,
            )
        }
        async fn call(session: &ExtensionSession) -> AssistantImages {
            let mut model = ImagesModel::openrouter("img-1");
            model.api = ImagesApi::Other("test-images".into());
            model.provider = "pkg".into();
            session
                .generate_plugin_images(
                    model,
                    ImagesContext::text("test"),
                    ImagesOptions::default(),
                )
                .await
        }
        let a = session(ok_images_request);
        assert_eq!(call(&a).await.response_id.as_deref(), Some("resp-1"));
        let b = session(failing_images_request);
        assert!(call(&b)
            .await
            .error_message
            .unwrap()
            .contains("error code 7"));
        assert_eq!(call(&a).await.response_id.as_deref(), Some("resp-1"));
        assert!(
            rpi_ai::images::get_images_api_provider(&ImagesApi::Other("test-images".into()))
                .is_none()
        );
        assert!(rpi_ai::images::get_images_api_provider(&ImagesApi::OpenrouterImages).is_some());
        a.snapshot()
            .unwrap()
            .active_flag()
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(call(&a)
            .await
            .error_message
            .unwrap()
            .contains("unavailable"));
        assert!(call(&ExtensionSession::none())
            .await
            .error_message
            .is_some());
        assert!(call(&b)
            .await
            .error_message
            .unwrap()
            .contains("error code 7"));
        b.begin_shutdown();
        assert!(call(&b)
            .await
            .error_message
            .unwrap()
            .contains("unavailable"));
    }
}
