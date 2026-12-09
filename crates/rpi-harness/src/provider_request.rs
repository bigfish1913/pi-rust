//! Provider request preparation shared by native Mini and persistent sessions.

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
    let mut options = pinned.merge_into(options.clone());
    if let Some(hooks) = hooks {
        if let Some(patch) = hooks.transform_context(model, &context) {
            if patch != ContextPatch::default() {
                patch.apply(context.to_mut());
            }
        }
        if let Some(patch) = hooks.before_request_async(model, &context, &options).await {
            patch.apply(&mut options);
        }
    }
    provider.stream_simple(model, &context, &options).await
}
