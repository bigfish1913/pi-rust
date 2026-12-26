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

/// Declares which tools an orchestrator may reach through a ToolProgram.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolReachability {
    All,
    Names(Vec<String>),
}

impl ToolReachability {
    /// Parse exact, case-sensitive tool names. An empty list allows no children.
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        if value == "all" {
            return Some(Self::All);
        }
        let names = value.as_array().filter(|names| names.len() <= 256)?;
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::with_capacity(names.len());
        for value in names {
            let name = value.as_str()?;
            if name.is_empty()
                || name.len() > 200
                || name.trim() != name
                || name.chars().any(char::is_control)
                || !seen.insert(name)
            {
                return None;
            }
            result.push(name.to_owned());
        }
        Some(Self::Names(result))
    }

    pub fn permits(&self, name: &str) -> bool {
        matches!(self, Self::All)
            || matches!(self, Self::Names(names) if names.iter().any(|candidate| candidate == name))
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::All => serde_json::Value::String("all".into()),
            Self::Names(names) => serde_json::json!(names),
        }
    }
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

/// A group of related tools. Namespace metadata is descriptive and never grants access.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolNamespace {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl ToolNamespace {
    pub fn matches(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|a| a == name)
    }
    pub fn listing(&self) -> serde_json::Value {
        let mut value = serde_json::json!({"name":self.name,"aliases":self.aliases});
        if let Some(description) = &self.description {
            value["description"] = description.clone().into();
        }
        value
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name.len() > 96
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("invalid tool namespace name".into());
        }
        if self.aliases.len() > 16
            || self.aliases.iter().any(|alias| {
                alias.is_empty()
                    || alias.len() > 96
                    || !alias
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return Err("invalid tool namespace alias".into());
        }
        if self.aliases.iter().any(|alias| alias == &self.name)
            || self
                .aliases
                .iter()
                .enumerate()
                .any(|(i, a)| self.aliases[..i].contains(a))
        {
            return Err("duplicate tool namespace alias".into());
        }
        if self
            .description
            .as_ref()
            .is_some_and(|value| value.len() > 1024)
            || self
                .instructions
                .as_ref()
                .is_some_and(|value| value.len() > 8192)
        {
            return Err("tool namespace text exceeds its limit".into());
        }
        Ok(())
    }
}

/// The effective tool view used by provider declarations and controller catalogs.
#[derive(Clone, Default)]
pub struct ToolLoadout {
    pub registered: Vec<Arc<dyn AgentTool>>,
    /// Pi's composition catalog. Inclusion never grants invocation rights.
    pub callable: Vec<Arc<dyn AgentTool>>,
    /// Initial provider declarations, before run-scoped discovery.
    pub declared: Vec<Arc<dyn AgentTool>>,
}

impl ToolLoadout {
    pub fn from_tools(mut tools: Vec<Arc<dyn AgentTool>>, active: &[String]) -> Self {
        tools.retain(|tool| tool.is_current());
        let active: std::collections::HashSet<_> = active.iter().collect();
        let callable = tools
            .iter()
            .filter(|tool| match tool.exposure() {
                LiveToolExposure::Direct => active.contains(&tool.schema().name),
                LiveToolExposure::CodeMode | LiveToolExposure::Deferred => true,
                LiveToolExposure::ModelOnly | LiveToolExposure::Hidden => false,
            })
            .cloned()
            .collect();
        let declared = tools
            .iter()
            .filter(|tool| {
                active.contains(&tool.schema().name)
                    && matches!(
                        tool.exposure(),
                        LiveToolExposure::Direct | LiveToolExposure::ModelOnly
                    )
            })
            .cloned()
            .collect();
        Self {
            registered: tools,
            callable,
            declared,
        }
    }

    pub fn get_exposure(&self, name: &str) -> Option<LiveToolExposure> {
        self.registered
            .iter()
            .find(|tool| tool.schema().name == name)
            .map(|tool| tool.exposure())
    }

    /// Resolve the group of a registered tool by its tool name.
    pub fn get_namespace(&self, name: &str) -> Option<&ToolNamespace> {
        self.registered
            .iter()
            .find(|tool| tool.schema().name == name)
            .and_then(|tool| tool.namespace())
    }

    pub fn prompt_guidelines(&self, name: &str) -> Vec<String> {
        self.registered
            .iter()
            .find(|tool| tool.schema().name == name)
            .map(|tool| tool.prompt_guidelines().to_vec())
            .unwrap_or_default()
    }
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
    if let Some(namespace) = tool.namespace() {
        entry["namespace"] = namespace.listing();
    }
    if let Some(reach) = tool.reaches_tools() {
        entry["reachesTools"] = reach.to_json();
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
    fn namespace(&self) -> Option<&ToolNamespace> {
        None
    }

    /// Additional restriction on nested ToolProgram calls. Never grants tool access.
    fn reaches_tools(&self) -> Option<&ToolReachability> {
        None
    }

    /// Optional display metadata. Never part of the provider input schema.
    fn renderer(&self) -> Option<&crate::presentation::ToolRenderer> {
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

    /// Registration preference before explicit host selection.
    fn default_active(&self) -> bool {
        self.live_metadata().is_none_or(|m| m.default_active)
    }
    /// Effective startup preference after applying host configuration.
    fn selected_by_default(&self) -> bool {
        self.default_active()
    }
    /// Prompt contributions are not part of the provider parameter schema.
    fn prompt_snippet(&self) -> Option<&str> {
        self.live_metadata()?.prompt_snippet.as_deref()
    }
    fn prompt_guidelines(&self) -> &[String] {
        self.live_metadata()
            .map_or(&[], |m| m.prompt_guidelines.as_slice())
    }
    /// Host-only token for the exact live publication. Never expose it in a catalog.
    fn live_registration_token(&self) -> Option<i32> {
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
