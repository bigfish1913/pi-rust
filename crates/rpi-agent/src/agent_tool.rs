//! Mirrors the tool-definition portion of `packages/agent/src/types.ts`
//! (`AgentTool<TParameters, TDetails>`).
//!
//! TS `AgentTool` extends `Tool` with `label`, optional `prepareArguments`,
//! `execute`, and per-tool `executionMode`. The Rust port keeps the same shape:
//! a struct-less `#[async_trait]` `AgentTool` returning the public `Tool`
//! schema from `rpi_ai`. Tools are held behind `Arc<dyn AgentTool>` so the agent
//! can store + dispatch them without generics.
//!
//! The `execute` signature carries an `on_update` callback (`&dyn Fn`) for
//! streaming partial results. The loop wraps it with an
//! `accepting_updates: Arc<AtomicBool>` gate so calls made after `execute`
//! resolves are no-ops — the late-update suppression invariant (plan §5.3).

use async_trait::async_trait;
use rpi_ai::types::Tool;
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::types::{AgentToolResult, ToolExecutionMode, ToolResultPartial};
use std::sync::Arc;

/// Controls where an active registration can be discovered and invoked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveToolExposure {
    #[default]
    Direct,
    Deferred,
    CodeMode,
    #[serde(rename = "model-only")]
    ModelOnly,
    #[serde(rename = "hidden")]
    Hidden,
}

/// Host-owned registration metadata, kept outside provider parameter schemas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveToolMetadata {
    pub default_active: bool,
    pub exposure: LiveToolExposure,
    pub prompt_snippet: Option<String>,
    pub prompt_guidelines: Vec<String>,
}

impl Default for LiveToolMetadata {
    fn default() -> Self {
        Self {
            default_active: true,
            exposure: LiveToolExposure::Direct,
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
        }
    }
}

/// Advisory hints supplied by the tool author, never an authorization decision.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// Shared public projection for bounded catalogs. Never copy registration handles.
pub fn catalog_entry(tool: &dyn AgentTool) -> serde_json::Value {
    let schema = tool.schema();
    let mut entry = serde_json::json!({"name":schema.name,"description":schema.description,"parameters":schema.parameters});
    if let Some(output) = tool.output_schema() {
        entry["outputSchema"] = output.definition().clone();
    }
    if let Some(hints) = tool.annotations() {
        entry["annotations"] = serde_json::json!(hints);
    }
    entry
}

/// A tool the agent can call. Mirrors TS `AgentTool<TParameters, TDetails>`.
///
/// Implementations are `Send + Sync` and conventionally held as
/// `Arc<dyn AgentTool>`. The loop looks up tools by `schema().name` matching a
/// `ToolCall::name`.
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// The provider-facing tool definition (name, description, parameters schema).
    fn schema(&self) -> &Tool;

    /// Optional schema of the machine-readable result in successful calls.
    fn output_schema(&self) -> Option<&rpi_ai::schema::ToolOutputSchema> {
        None
    }

    fn annotations(&self) -> Option<&ToolAnnotations> {
        None
    }

    /// Human-readable label for UI display.
    fn label(&self) -> &str;

    /// Host-owned plugin registration used to scope argument preparation.
    /// Distinct from a live selection's identity and never sent to providers.
    fn preparation_owner(&self) -> Option<u64> {
        None
    }

    /// Session-local owner of a dynamically registered tool. A replacement
    /// from the same owner may retain an explicit selection across refreshes.
    fn live_registration_owner(&self) -> Option<u64> {
        None
    }

    fn live_metadata(&self) -> Option<&LiveToolMetadata> {
        None
    }
    /// Only a trusted host binding can opt a program entry into the extra
    /// catalog. A model-supplied name or an external tool schema is insufficient.
    fn is_codemode_entry(&self) -> bool {
        false
    }
    fn exposure(&self) -> LiveToolExposure {
        self.live_metadata()
            .map_or(LiveToolExposure::Direct, |m| m.exposure)
    }
    fn codemode_only(&self) -> bool {
        self.exposure() == LiveToolExposure::CodeMode
    }
    fn model_only(&self) -> bool {
        self.exposure() == LiveToolExposure::ModelOnly
    }
    fn hidden(&self) -> bool {
        self.exposure() == LiveToolExposure::Hidden
    }
    fn is_current(&self) -> bool {
        true
    }
    fn tool_source(&self) -> &'static str {
        "host"
    }
    /// Host-derived source of a dynamically registered tool. Explicit
    /// selections only continue across reloads when this identity matches.
    fn live_registration_source(&self) -> Option<&str> {
        None
    }

    /// Per-tool execution-mode override. `Sequential` forces one-at-a-time for
    /// the whole batch when any tool in it returns `Sequential`; `Parallel`
    /// (default) allows concurrency.
    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    /// Optional compatibility shim for raw tool-call arguments before schema
    /// validation. Default is identity. Mirrors TS `prepareArguments`.
    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        Ok(args)
    }

    /// Execute the tool call. Throw via `Err(AgentError)` on failure — the loop
    /// encodes the error message into an error `ToolResultMessage`.
    ///
    /// `on_update` streams partial results. It is passed as an `Arc<dyn Fn>`
    /// (not a borrow) so a tool may clone it into a background task that emits
    /// progress after `execute` has returned its main result — e.g. a bash tool
    /// whose throttled output flusher outlives the `await` point. Calls made
    /// after the loop has flipped its `accepting_updates` gate to false are
    /// silently dropped by the loop (late-update suppression, invariant §5.3);
    /// the tool never needs to track settlement itself.
    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError>;
}
