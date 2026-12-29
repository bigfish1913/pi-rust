//! Provider request preparation shared by native Mini and persistent sessions.

mod context;
use std::borrow::Cow;

use rpi_ai::{
    AssistantMessageEventStream, Context, ContextPatch, Model, Provider, ProviderHooks,
    SimpleStreamOptions,
};

use crate::types::AgentHarnessStreamOptions;

/// Open a selected provider's stream with pinned options and per-request hooks.
/// Context stays borrowed unless a hook provides a nonempty patch. The request
/// hook sees the patched context and merged options before adding its own patch.
/// Cancellation and terminal response observation belong to the agent loop.
pub async fn open_provider_stream(
    provider: &dyn Provider,
    model: &Model,
    context: &Context,
    options: &SimpleStreamOptions,
    pinned: &AgentHarnessStreamOptions,
    hooks: Option<&dyn ProviderHooks>,
) -> AssistantMessageEventStream {
    let mut context = Cow::Borrowed(context);
    let mut request_model = Cow::Borrowed(model);
    let mut options = pinned.merge_into(options.clone());
    if let Some(hooks) = hooks {
        if let Some(patch) = hooks.transform_context(model, &context) {
            if patch != ContextPatch::default() {
                patch.apply(context.to_mut());
            }
        }
        if hooks.has_execution_hook("transform_context")
            || hooks.has_execution_hook("context_source")
        {
            if let Err(reason) = context::transform(hooks, model, &mut context, &options).await {
                return blocked_stream(model, reason).await;
            }
        }
        if hooks.has_execution_hook("before_provider_request") {
            let event = serde_json::json!({"sessionId":options.session_id,"provider":model.provider,"model":model.id,"messageCount":context.messages.len(),"tools":context.tools.iter().map(|t|&t.name).collect::<Vec<_>>()});
            if let Err(reason) = hooks
                .execution_hook("before_provider_request", event, options.signal.clone())
                .await
            {
                return blocked_stream(model, reason).await;
            }
        }
        if let Some(patch) = hooks.before_request_async(model, &context, &options).await {
            // Providers layer options on top of model defaults. Mask touched
            // defaults for this call so deleting a header cannot resurrect it.
            if let (Some(changes), Some(defaults)) = (&patch.headers, &model.headers) {
                let touched = |key: &String| changes.keys().any(|k| k.eq_ignore_ascii_case(key));
                if defaults.keys().any(touched) {
                    let mut remaining = defaults.clone();
                    remaining.retain(|key, _| !touched(key));
                    request_model.to_mut().headers = Some(remaining);
                }
            }
            patch.apply(&mut options);
        }
    }
    let request_limit =
        request_model.max_request_bytes(rpi_ai::request_budget::max_request_bytes());
    if let Err(reason) = rpi_ai::request_budget::preflight(&mut context, request_limit) {
        return error_stream(model, reason.to_owned()).await;
    }
    provider
        .stream_simple(&request_model, &context, &options)
        .await
}

async fn blocked_stream(model: &Model, reason: String) -> AssistantMessageEventStream {
    error_stream(model, format!("Extension rejected request: {reason}")).await
}

async fn error_stream(model: &Model, reason: String) -> AssistantMessageEventStream {
    let (mut producer, stream) = rpi_ai::event_stream::create_assistant_message_event_stream();
    let error = rpi_ai::AssistantMessage::terminal(
        model.api.clone(),
        &model.provider,
        &model.id,
        rpi_ai::types::StopReason::Error,
        reason,
        0,
    );
    producer
        .push(rpi_ai::types::AssistantMessageEvent::Error {
            reason: rpi_ai::types::ErrorReason::Error,
            error,
        })
        .await;
    stream
}
