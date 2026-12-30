//! Mirrors `packages/ai/src/models.ts` — `Model<TApi>` + the compatibility structs.
//!
//! The compat structs (`AnthropicMessagesCompat`, etc.) are kept here rather than in
//! `types.rs` because they are model-layer configuration, not the core message
//! contract. Providers read them off `Model` to decide request shaping.

use crate::types::{
    Api, ImageOutputModality, InputModality, ModelCost, ProviderId, ThinkingLevel, ThinkingLevelMap,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Compatibility flags for Anthropic Messages-compatible APIs.
/// Mirrors TS `AnthropicMessagesCompat`. `Default` matches the documented defaults
/// at each field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct AnthropicMessagesCompat {
    /// Default: true.
    pub supports_eager_tool_input_streaming: Option<bool>,
    /// Default: true.
    pub supports_long_cache_retention: Option<bool>,
    /// Default: false.
    pub send_session_affinity_headers: Option<bool>,
    /// Default: true.
    pub supports_cache_control_on_tools: Option<bool>,
    /// Default: true.
    pub supports_temperature: Option<bool>,
    /// Default: false.
    pub force_adaptive_thinking: Option<bool>,
    /// Replay unsigned thinking as `{type:"thinking", signature:""}` instead of
    /// degrading it to text. Default: false for first-party `anthropic`
    /// (which rejects empty signatures); true for other Anthropic-compatible
    /// providers, which emit unsigned thinking and expect it replayed (for
    /// example Xiaomi MiMo's `/anthropic` endpoint).
    pub allow_empty_signature: Option<bool>,
    /// Default: false.
    pub supports_strict_tools: Option<bool>,
    /// Default: true for first-party Anthropic (except Haiku / Claude ≤ 4.4); false otherwise.
    pub supports_tool_references: Option<bool>,
    pub session_affinity_format: Option<SessionAffinityFormat>,
    pub supports_mid_convo_effort: Option<bool>,
    pub supports_mid_convo_system_messages: Option<bool>,
    pub supports_mid_convo_tool_changes: Option<bool>,
    pub supports_message_threads: Option<bool>,
    pub allowed_fallback_models: Option<Vec<AnthropicAllowedFallbackModel>>,
}

/// A fallback model a gateway may route to when the primary is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct AnthropicAllowedFallbackModel {
    pub provider: String,
    pub model: String,
    pub cost: serde_json::Value,
}

impl AnthropicMessagesCompat {
    /// Resolve a flag to its effective value given the documented default.
    pub fn eager_tool_input_streaming(&self) -> bool {
        self.supports_eager_tool_input_streaming.unwrap_or(true)
    }
    pub fn long_cache_retention(&self) -> bool {
        self.supports_long_cache_retention.unwrap_or(true)
    }
    pub fn cache_control_on_tools(&self) -> bool {
        self.supports_cache_control_on_tools.unwrap_or(true)
    }
    pub fn temperature(&self) -> bool {
        self.supports_temperature.unwrap_or(true)
    }
    pub fn adaptive_thinking(&self) -> bool {
        self.force_adaptive_thinking.unwrap_or(false)
    }
    /// Explicit value with the first-party `anthropic` default (false).
    pub fn empty_signature(&self) -> bool {
        self.allow_empty_signature.unwrap_or(false)
    }
    /// Effective value for a request to `provider`. Unset keeps the safe text
    /// downgrade for first-party `anthropic` and preserves unsigned thinking
    /// for other Anthropic-compatible providers; an explicit value always wins.
    pub fn empty_signature_for(&self, provider: &str) -> bool {
        self.allow_empty_signature
            .unwrap_or(provider != "anthropic")
    }
    pub fn strict_tools(&self) -> bool {
        self.supports_strict_tools.unwrap_or(false)
    }
    pub fn tool_references(&self) -> bool {
        // Mirrors defaultSupportsToolReferences: true for first-party Anthropic
        // except Haiku and Claude ≤ 4.4. The model catalog overrides this for
        // non-Anthropic providers (false).
        self.supports_tool_references.unwrap_or(true)
    }
}

/// Whether the next request carries the model's own prior reasoning back to it.
///
/// This decides what the system prompt may claim about the working-state
/// channel: when reasoning *is* replayed, telling the model "reasoning is not
/// carried into your next turn" is simply false, and the instruction to restate
/// the plan every turn becomes busy-work (the re-plan symptom in
/// `docs/debugging/llm-repetition-forensics.md`).
///
/// - `openai-completions`: with `compat.requiresThinkingAsText` (text parts) or
///   `compat.requiresReasoningContent` (a separate reasoning_content field).
/// - `openai-responses`: valid same-model reasoning items are replayed as input.
/// - `anthropic-messages`: thinking blocks are echoed back with their signature.
/// - everything else: reasoning is dropped, so the model cannot see it again.
pub fn prior_reasoning_is_replayed(model: &Model) -> bool {
    match model.api {
        Api::OpenaiCompletions => matches!(
            model.compat.as_ref(),
            Some(StreamingProtocolCompat::OpenaiCompletions(compat))
                if compat.requires_thinking_as_text == Some(true)
                    || compat.requires_reasoning_content == Some(true)
        ),
        Api::OpenaiResponses | Api::AzureOpenaiResponses | Api::OpenaiCodexResponses => true,
        Api::AnthropicMessages => true,
        _ => false,
    }
}

/// One value in `compat.chatTemplateKwargs` / `chatTemplateArgs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatTemplateValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Variable(ChatTemplateVariable),
}

/// Placeholder in a chat-template value resolved from the active thinking level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatTemplateVariable {
    #[serde(rename = "$var")]
    pub variable: ChatTemplateVariableKind,
    #[serde(default, rename = "omitWhenOff")]
    pub omit_when_off: bool,
}

/// Thinking-level-derived values a chat template may reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatTemplateVariableKind {
    #[serde(rename = "thinking.enabled")]
    ThinkingEnabled,
    #[serde(rename = "thinking.budget")]
    ThinkingBudget,
    #[serde(rename = "thinking.effort")]
    ThinkingEffort,
}

/// Routing preferences for a Vercel AI Gateway endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct VercelGatewayRouting {
    pub only: Option<Vec<String>>,
    pub order: Option<Vec<String>>,
}

/// Wire field name that carries the resolved thinking-token budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingTokenBudgetField {
    ThinkingBudget,
    ThinkingBudgetTokens,
    ThinkingTokenBudget,
}

impl ThinkingTokenBudgetField {
    /// Wire field name for this budget placement.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ThinkingBudget => "thinking_budget",
            Self::ThinkingBudgetTokens => "thinking_budget_tokens",
            Self::ThinkingTokenBudget => "thinking_token_budget",
        }
    }
}

/// Wire format for cache-control annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheControlFormat {
    Anthropic,
}

/// Session-affinity header flavor used by a gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionAffinityFormat {
    Openai,
    OpenaiNosession,
    Openrouter,
}

/// Compatibility flags for OpenAI Completions-compat APIs. Mirrors pi-ai's
/// `OpenAICompletionsCompat` so declared catalogs round-trip without losing
/// provider metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenaiCompletionsCompat {
    pub prompt_cache_key_mode: Option<crate::cache::PromptCacheKeyMode>,
    pub supports_store: Option<bool>,
    pub supports_developer_role: Option<bool>,
    pub supports_reasoning_effort: Option<bool>,
    pub supports_usage_in_streaming: Option<bool>,
    pub supports_finish_reason: Option<bool>,
    pub max_tokens_field: Option<MaxTokensField>,
    pub requires_tool_result_name: Option<bool>,
    pub requires_assistant_after_tool_result: Option<bool>,
    pub requires_non_null_assistant_content: Option<bool>,
    pub requires_tools_with_tool_history: Option<bool>,
    pub requires_thinking_as_text: Option<bool>,
    /// Replay prior assistant thinking in the wire reasoning_content field.
    /// Opt-in per model; ordinary OpenAI endpoints keep their existing shape.
    #[serde(alias = "requiresReasoningContentOnAssistantMessages")]
    pub requires_reasoning_content: Option<bool>,
    /// Request format for thinking. Unset keeps the OpenAI request shape.
    pub thinking_format: Option<OpenaiThinkingFormat>,
    pub chat_template_kwargs: Option<BTreeMap<String, ChatTemplateValue>>,
    pub chat_template_args: Option<BTreeMap<String, ChatTemplateValue>>,
    pub open_router_routing: Option<serde_json::Value>,
    pub vercel_gateway_routing: Option<VercelGatewayRouting>,
    pub zai_tool_stream: Option<bool>,
    pub thinking_token_budget_field: Option<ThinkingTokenBudgetField>,
    pub supports_thinking_token_budget: Option<bool>,
    #[serde(rename = "supportsOpenAIGrammarTools")]
    pub supports_openai_grammar_tools: Option<bool>,
    pub supports_mid_convo_system_messages: Option<bool>,
    pub supports_mid_convo_tool_additions: Option<bool>,
    /// Whether the endpoint counts hidden reasoning tokens against the same
    /// completion budget `max_tokens` describes (DeepSeek v4 reasoning models,
    /// several OpenAI-compat relays). When set, a request that enables thinking
    /// reserves the level's reasoning budget on top of `Model::max_tokens` so a
    /// long chain of thought cannot starve the answer into
    /// `finish_reason: "length"` with an empty or clipped message.
    /// Opt-in per model; unset keeps the previous single-budget behaviour.
    pub reasoning_counts_toward_max_tokens: Option<bool>,
    pub supports_strict_mode: Option<bool>,
    pub cache_control_format: Option<CacheControlFormat>,
    pub send_session_affinity_headers: Option<bool>,
    pub session_affinity_format: Option<SessionAffinityFormat>,
    pub supports_long_cache_retention: Option<bool>,
    pub vllm_priority: Option<i64>,
}

/// Explicit wire formats for OpenAI-compatible requests. Upstream catalog
/// labels select a JSON shape, independent of provider identity or endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenaiThinkingFormat {
    /// A typed thinking switch with a separate effort field.
    #[serde(rename = "ant-ling")]
    TypedSwitch,
    /// Resolve the declared `chat_template_args` fields.
    #[serde(rename = "baseten")]
    TemplateArgs,
    /// Resolve the declared `chat_template_kwargs` fields.
    ChatTemplate,
    /// Existing typed thinking switch for older callers.
    Deepseek,
    /// Send `reasoning_effort` when supported.
    Openai,
    /// Put the requested effort under `reasoning.effort`.
    #[serde(rename = "openrouter")]
    NestedEffort,
    /// Send a top-level `enable_thinking` boolean.
    #[serde(rename = "qwen")]
    EnableThinking,
    /// Send `enable_thinking` and `preserve_thinking` as template kwargs.
    #[serde(rename = "qwen-chat-template")]
    PreserveTemplate,
    /// Send the effort as a `thinking` string.
    StringThinking,
    /// Put a boolean under `reasoning.enabled`.
    #[serde(rename = "together")]
    NestedSwitch,
    /// Keep prior thinking when the typed thinking switch is enabled.
    #[serde(rename = "zai")]
    PreserveTypedSwitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxCompletionTokens,
    MaxTokens,
}

/// Compatibility flags for OpenAI Responses-compat APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenaiResponsesCompat {
    pub prompt_cache_key_mode: Option<crate::cache::PromptCacheKeyMode>,
    pub supports_explicit_prompt_cache_mode: Option<bool>,
    pub supports_developer_role: Option<bool>,
    pub supports_mid_convo_system_messages: Option<bool>,
    pub session_affinity_format: Option<SessionAffinityFormat>,
    pub supports_long_cache_retention: Option<bool>,
    pub supports_strict_mode: Option<bool>,
    #[serde(rename = "supportsOpenAIGrammarTools")]
    pub supports_openai_grammar_tools: Option<bool>,
    pub supports_additional_tools: Option<bool>,
    pub supports_tool_search: Option<bool>,
    pub supports_mid_convo_effort: Option<bool>,
    pub supports_max_output_tokens: Option<bool>,
}

/// Compatibility flags for Bedrock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct BedrockCompat {
    pub supports_strict_mode: Option<bool>,
    pub supports_reasoning_replay: Option<bool>,
}

/// Compatibility flags for the Mistral Conversations API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct MistralConversationsCompat {
    pub supports_mid_convo_system_messages: Option<bool>,
    pub supports_strict_mode: Option<bool>,
}

/// Compatibility flags for the Google Generative Language API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct GoogleCompat {
    pub supports_strict_mode: Option<bool>,
    pub thinking_config: Option<GoogleThinkingConfig>,
    pub requires_tool_call_id: Option<bool>,
}

/// Thinking configuration shape accepted by the Google API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoogleThinkingConfig {
    Budget,
    Level,
}

/// Compatibility flags for the System One API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct SystemOneCompat {
    pub image_input: Option<SystemOneImageInput>,
    pub send_image_opt_in_header: Option<bool>,
}

/// Wire representation used when sending images to System One.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemOneImageInput {
    Assets,
    Images,
    StateImageUrls,
}

/// Per-API compat blob. Matches the TS `compat?` discriminator on `Model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamingProtocolCompat {
    AnthropicMessages(AnthropicMessagesCompat),
    OpenaiCompletions(OpenaiCompletionsCompat),
    OpenaiResponses(OpenaiResponsesCompat),
    Bedrock(BedrockCompat),
    MistralConversations(MistralConversationsCompat),
    Google(GoogleCompat),
    SystemOne(SystemOneCompat),
    /// Custom / unknown API compat (opaque passthrough).
    Other(serde_json::Value),
    /// No compat configured (default for faux and simple providers).
    None,
}

impl Default for StreamingProtocolCompat {
    fn default() -> Self {
        StreamingProtocolCompat::None
    }
}

impl StreamingProtocolCompat {
    pub fn as_anthropic(&self) -> Option<&AnthropicMessagesCompat> {
        match self {
            StreamingProtocolCompat::AnthropicMessages(c) => Some(c),
            _ => None,
        }
    }
}

/// Provider input limits and cache-safe preprocessing metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelInputLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<ModelImageInputLimits>,
}

/// Per-message and per-request image count limits and optional resize bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelImageInputLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<ModelImageResizeOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_message: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_request: Option<u64>,
}

/// Image resize bounds applied before upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelImageResizeOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u64>,
}

/// Prompt-cache lifetimes in seconds, per retention tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelPromptCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<u64>,
}

type SamplingParams = serde_json::Map<String, serde_json::Value>;
/// Sampling parameter overrides keyed by clamped thinking level.
pub type SamplingParamsByThinkingLevel = BTreeMap<ThinkingLevel, SamplingParams>;

/// What a catalog entry is for. Chat is the default so older declarations keep
/// their existing meaning when they omit the discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ModelType {
    #[default]
    Chat,
    Image,
    Classifier,
}

fn is_chat(model_type: &ModelType) -> bool {
    *model_type == ModelType::Chat
}

/// A model entry. Mirrors TS `Model<TApi>`; the generic is erased to a runtime
/// `Api` field so a single `Model` works for every provider.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub provider: ProviderId,
    pub base_url: String,
    #[serde(default, rename = "type", skip_serializing_if = "is_chat")]
    pub model_type: ModelType,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    /// Provider-native effort labels in selection order. The first is the fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default)]
    pub input: Vec<InputModality>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ModelInputLimits>,
    #[serde(default)]
    pub cost: ModelCost,
    /// Whether pricing was explicitly supplied, including intentionally free models.
    #[serde(default)]
    pub cost_configured: bool,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default)]
    pub max_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<ImageOutputModality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache: Option<ModelPromptCache>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params_by_thinking_level: Option<SamplingParamsByThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<StreamingProtocolCompat>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("id", &self.id)
            .field("api", &self.api)
            .field("provider", &self.provider)
            .field("reasoning", &self.reasoning)
            .field("context_window", &self.context_window)
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

impl Model {
    /// Construct a minimal model with empty cost + zeroed windows.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        api: Api,
        provider: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api,
            provider: provider.into(),
            base_url: base_url.into(),
            model_type: ModelType::Chat,
            reasoning: false,
            thinking_level_map: None,
            supported_thinking_levels: None,
            input: vec![InputModality::Text],
            input_limits: None,
            cost: ModelCost::default(),
            cost_configured: false,
            context_window: 0,
            max_tokens: 0,
            output: None,
            rank: None,
            label: None,
            prompt_cache: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            headers: None,
            compat: None,
        }
    }

    /// Merge base sampling params with the selected thinking level's overrides,
    /// matching pi-ai's `resolveSamplingParams` precedence.
    pub fn resolved_sampling_params(
        &self,
        level: ThinkingLevel,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        let effective = if self.reasoning {
            self.clamp_thinking_level(level)
        } else {
            ThinkingLevel::Off
        };
        let level_params = self
            .sampling_params_by_thinking_level
            .as_ref()
            .and_then(|params| params.get(&effective));
        if self.sampling_params.is_none() && level_params.is_none() {
            return None;
        }
        // Metadata round-trips unchanged. Only validated sampling controls may
        // cross the wire, never arbitrary replacements for host-owned fields.
        let mut merged = SamplingParams::new();
        for params in [self.sampling_params.as_ref(), level_params]
            .into_iter()
            .flatten()
        {
            for (key, value) in params {
                let valid = match key.as_str() {
                    "temperature" => value.as_f64().is_some_and(|v| (0.0..=2.0).contains(&v)),
                    "top_p" | "min_p" => value.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)),
                    "frequency_penalty" | "presence_penalty" => {
                        value.as_f64().is_some_and(|v| (-2.0..=2.0).contains(&v))
                    }
                    "top_k" => value.as_u64().is_some_and(|v| v <= u32::MAX as u64),
                    "seed" => value.as_i64().is_some(),
                    "repetition_penalty" => value.as_f64().is_some_and(|v| v > 0.0),
                    _ => false,
                };
                if valid {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        Some(merged)
    }

    /// Effective byte limit for context preparation, summaries and final HTTP bodies.
    pub fn request_byte_limit(&self) -> usize {
        self.max_request_bytes(crate::request_budget::max_request_bytes())
    }

    /// Model-declared request ceiling, capped by the process-wide budget.
    pub fn max_request_bytes(&self, global: usize) -> usize {
        self.input_limits
            .as_ref()
            .and_then(|limits| limits.max_request_bytes)
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| *limit > 0)
            .map_or(global, |limit| limit.min(global))
    }

    /// Explicit zero rates and built-in nonzero rates both count as known pricing.
    pub fn has_pricing(&self) -> bool {
        self.cost_configured || self.cost != ModelCost::default()
    }

    /// Non-reasoning models only offer `off`. Reasoning models use the declared
    /// list in order. Without a declaration the legacy map controls standard levels.
    pub fn supported_thinking_levels(&self) -> Vec<ThinkingLevel> {
        use crate::types::ThinkingLevel::*;
        if !self.reasoning {
            return vec![Off];
        }
        if let Some(declared) = &self.supported_thinking_levels {
            // A token budget has no representation for native effort strings.
            let budget_only = self.api == Api::AnthropicMessages
                && !matches!(&self.compat, Some(StreamingProtocolCompat::AnthropicMessages(c)) if c.adaptive_thinking());
            let mut levels = Vec::new();
            for &level in declared {
                if budget_only && matches!(level, Provider(_)) {
                    continue;
                }
                if !levels.contains(&level) {
                    levels.push(level);
                }
            }
            if levels.is_empty() {
                levels.push(Off);
            }
            return levels;
        }
        let map = self.thinking_level_map.as_ref();
        let supported = |lvl: crate::types::ThinkingLevel| -> bool {
            match map.and_then(|m| m.get(&lvl)) {
                Some(None) => false,   // explicitly null → unsupported
                Some(Some(_)) => true, // mapped → supported
                None => true,          // absent → use provider default (supported)
            }
        };
        let mut levels = vec![Off, Minimal, Low, Medium, High];
        // xhigh/max only when their map entry is a non-null string.
        if matches!(map.and_then(|m| m.get(&Xhigh)), Some(Some(_))) {
            levels.push(Xhigh);
        }
        if matches!(map.and_then(|m| m.get(&Max)), Some(Some(_))) {
            levels.push(Max);
        }
        levels.retain(|&lvl| supported(lvl));
        levels
    }

    /// An explicit list accepts an exact match and falls back to its first entry.
    /// Legacy standard levels use the nearest lower supported level or the minimum.
    pub fn clamp_thinking_level(&self, requested: ThinkingLevel) -> ThinkingLevel {
        let supported = self.supported_thinking_levels();
        if self.supported_thinking_levels.is_some() {
            return if supported.contains(&requested) {
                requested
            } else {
                supported[0]
            };
        }
        if matches!(requested, ThinkingLevel::Provider(_)) {
            return supported.first().copied().unwrap_or(ThinkingLevel::Off);
        }
        supported
            .iter()
            .rev()
            .find(|&&level| level <= requested)
            .or_else(|| supported.first())
            .copied()
            .unwrap_or(crate::types::ThinkingLevel::Off)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThinkingLevel::*;

    #[test]
    fn declared_native_labels_preserve_order_and_override_legacy_map() {
        let mut model = Model::new("model", "Model", Api::OpenaiResponses, "test", "");
        model.reasoning = true;
        let ultra = ThinkingLevel::parse("ultra").unwrap();
        let persistent = ThinkingLevel::parse("persistent").unwrap();
        assert_eq!(model.clamp_thinking_level(ultra), Off);
        model.thinking_level_map = Some([(Low, None)].into());
        model.supported_thinking_levels = Some(vec![persistent, Low, ultra]);
        assert_eq!(model.supported_thinking_levels(), [persistent, Low, ultra]);
        assert_eq!(model.clamp_thinking_level(ultra), ultra);
        assert_eq!(model.clamp_thinking_level(Low), Low);
        assert_eq!(model.clamp_thinking_level(Medium), persistent);
        model.supported_thinking_levels = Some(vec![ultra, Low, ultra]);
        assert_eq!(model.supported_thinking_levels(), [ultra, Low]);
        model.supported_thinking_levels = Some(vec![]);
        assert_eq!(model.supported_thinking_levels(), [Off]);
        assert_eq!(model.clamp_thinking_level(High), Off);
        model.supported_thinking_levels = Some(vec![persistent]);
        model.reasoning = false;
        assert_eq!(model.supported_thinking_levels(), [Off]);
        assert_eq!(model.clamp_thinking_level(persistent), Off);
    }

    #[test]
    fn thinking_labels_round_trip_as_json_strings_and_map_keys() {
        let longest = "深".repeat(21) + "!";
        for label in ["medium", "ultra", "Persistent", &longest] {
            let level = ThinkingLevel::parse(label).unwrap();
            assert_eq!(level.as_str(), label);
            let value = serde_json::json!({(label): label});
            let map: ThinkingLevelMap = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(map[&level].as_deref(), Some(label));
            assert_eq!(serde_json::to_value(map).unwrap(), value);
        }
        for invalid in ["", "two words", "off\n", "x\0y", &(longest + "!")] {
            assert!(ThinkingLevel::parse(invalid).is_none());
            assert!(serde_json::from_value::<ThinkingLevel>(serde_json::json!(invalid)).is_err());
        }
    }

    #[test]
    fn model_metadata_and_extended_compat_round_trip() {
        let value = serde_json::json!({
            "id": "m",
            "name": "Model",
            "api": "openai-completions",
            "provider": "p",
            "baseUrl": "https://example.test/v1",
            "reasoning": true,
            "input": ["text", "image"],
            "inputLimits": {
                "maxRequestBytes": 65536,
                "images": {
                    "resize": { "maxWidth": 2048, "maxHeight": 1024, "maxBytes": 4096, "jpegQuality": 85 },
                    "maxPerMessage": 4,
                    "maxPerRequest": 8
                }
            },
            "cost": { "input": 1.0, "output": 2.0, "cacheRead": 0.5, "cacheWrite": 0.25 },
            "contextWindow": 100000,
            "maxTokens": 8192,
            "rank": -2,
            "label": "preset",
            "promptCache": { "short": 300, "long": 3600 },
            "samplingParams": { "temperature": 0.5 },
            "samplingParamsByThinkingLevel": {
                "off": { "temperature": 0.1 },
                "high": { "temperature": 0.7, "top_p": 0.9 }
            },
            "compat": {
                "openaiCompletions": {
                    "thinkingFormat": "qwen-chat-template",
                    "requiresNonNullAssistantContent": true,
                    "requiresToolsWithToolHistory": true,
                    "chatTemplateKwargs": {
                        "enable_thinking": { "$var": "thinking.enabled" },
                        "budget": { "$var": "thinking.budget", "omitWhenOff": true },
                        "effort": { "$var": "thinking.effort" },
                        "fixed": 3
                    },
                    "zaiToolStream": true,
                    "thinkingTokenBudgetField": "thinking_budget_tokens",
                    "supportsThinkingTokenBudget": true,
                    "supportsOpenAIGrammarTools": true,
                    "supportsMidConvoSystemMessages": true,
                    "supportsMidConvoToolAdditions": true,
                    "cacheControlFormat": "anthropic",
                    "sessionAffinityFormat": "openrouter",
                    "vercelGatewayRouting": { "only": ["a"] },
                    "vllmPriority": 3
                }
            }
        });
        let model: Model = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            model
                .input_limits
                .as_ref()
                .unwrap()
                .images
                .as_ref()
                .unwrap()
                .max_per_request,
            Some(8)
        );
        assert_eq!(model.rank, Some(-2));
        assert_eq!(model.label.as_deref(), Some("preset"));
        assert_eq!(model.prompt_cache.as_ref().unwrap().long, Some(3600));
        assert_eq!(
            model.sampling_params_by_thinking_level.as_ref().unwrap()[&High]["temperature"],
            serde_json::json!(0.7)
        );
        let Some(StreamingProtocolCompat::OpenaiCompletions(compat)) = model.compat.as_ref() else {
            panic!("missing completions compat");
        };
        assert_eq!(
            compat.thinking_format,
            Some(OpenaiThinkingFormat::PreserveTemplate)
        );
        assert_eq!(compat.vllm_priority, Some(3));
        assert_eq!(
            compat.chat_template_kwargs.as_ref().unwrap()["budget"],
            ChatTemplateValue::Variable(ChatTemplateVariable {
                variable: ChatTemplateVariableKind::ThinkingBudget,
                omit_when_off: true,
            })
        );
        let round_trip: Model =
            serde_json::from_value(serde_json::to_value(&model).unwrap()).unwrap();
        assert_eq!(round_trip, model);
        for format in [
            "ant-ling",
            "baseten",
            "chat-template",
            "deepseek",
            "openai",
            "openrouter",
            "qwen",
            "qwen-chat-template",
            "string-thinking",
            "together",
            "zai",
        ] {
            let compat: OpenaiCompletionsCompat =
                serde_json::from_value(serde_json::json!({ "thinkingFormat": format })).unwrap();
            assert_eq!(
                serde_json::to_value(compat).unwrap()["thinkingFormat"],
                format
            );
        }
    }

    #[test]
    fn model_types_round_trip() {
        let image: Model = serde_json::from_value(serde_json::json!({
            "id": "img",
            "name": "Img",
            "api": "openrouter-images",
            "provider": "p",
            "baseUrl": "https://example.test/v1",
            "type": "image",
            "input": ["text"],
            "output": ["text", "image"],
            "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0}
        }))
        .unwrap();
        assert_eq!(image.model_type, ModelType::Image);
        assert_eq!(
            image.output,
            Some(vec![ImageOutputModality::Text, ImageOutputModality::Image])
        );
        assert!(!image.reasoning);
        assert_eq!(image.max_tokens, 0);
        let image_json = serde_json::to_value(&image).unwrap();
        assert_eq!(image_json["type"], "image");
        assert_eq!(image_json["output"], serde_json::json!(["text", "image"]));

        let classifier: Model = serde_json::from_value(serde_json::json!({
            "id": "cls",
            "name": "Cls",
            "api": "typesafe-system-one",
            "provider": "p",
            "baseUrl": "https://example.test/v1",
            "type": "classifier",
            "contextWindow": 4096,
            "compat": {"systemOne": {"imageInput": "state-image-urls", "sendImageOptInHeader": true}}
        }))
        .unwrap();
        assert_eq!(classifier.model_type, ModelType::Classifier);
        assert_eq!(classifier.context_window, 4096);
        let Some(StreamingProtocolCompat::SystemOne(compat)) = classifier.compat.as_ref() else {
            panic!("missing system-one compat");
        };
        assert_eq!(
            compat.image_input,
            Some(SystemOneImageInput::StateImageUrls)
        );
        assert_eq!(compat.send_image_opt_in_header, Some(true));

        let chat = Model::new("chat", "Chat", Api::OpenaiCompletions, "p", "");
        assert!(serde_json::to_value(&chat).unwrap().get("type").is_none());
    }

    #[test]
    fn resolved_sampling_params_merge_level_overrides_over_base() {
        let mut model = Model::new("m", "M", Api::OpenaiCompletions, "p", "");
        model.reasoning = true;
        model.sampling_params = Some(
            serde_json::from_value(serde_json::json!({
                "temperature": 0.5, "top_p": 0.8
            }))
            .unwrap(),
        );
        model.sampling_params_by_thinking_level = Some(BTreeMap::from([(
            High,
            serde_json::from_value(serde_json::json!({"temperature": 0.7})).unwrap(),
        )]));
        let high = model.resolved_sampling_params(High).unwrap();
        assert_eq!(high["temperature"], serde_json::json!(0.7));
        assert_eq!(high["top_p"], serde_json::json!(0.8));
        let low = model.resolved_sampling_params(Low).unwrap();
        assert_eq!(low["temperature"], serde_json::json!(0.5));
        model.reasoning = false;
        model.sampling_params_by_thinking_level = Some(BTreeMap::from([(
            Off,
            serde_json::from_value(serde_json::json!({"temperature": 0.1})).unwrap(),
        )]));
        assert_eq!(
            model.resolved_sampling_params(High).unwrap()["temperature"],
            serde_json::json!(0.1)
        );
    }

    #[test]
    fn model_request_limit_only_lowers_the_global_ceiling() {
        let mut model = Model::new("m", "M", Api::OpenaiCompletions, "p", "");
        assert_eq!(model.max_request_bytes(1024), 1024);
        model.input_limits = Some(ModelInputLimits {
            max_request_bytes: Some(512),
            ..Default::default()
        });
        assert_eq!(model.max_request_bytes(1024), 512);
        assert_eq!(model.max_request_bytes(256), 256);
        model.input_limits = Some(ModelInputLimits {
            max_request_bytes: Some(0),
            ..Default::default()
        });
        assert_eq!(model.max_request_bytes(1024), 1024);
    }

    #[test]
    fn thinking_levels_follow_reasoning_capability_and_model_map() {
        let mut model = Model::new("model", "Model", Api::OpenaiResponses, "test", "");
        assert_eq!(model.supported_thinking_levels(), [Off]);
        model.reasoning = true;
        assert_eq!(
            model.supported_thinking_levels(),
            [Off, Minimal, Low, Medium, High]
        );
        model.thinking_level_map =
            Some([(Off, None), (High, None), (Xhigh, Some("xhigh".into()))].into());
        assert_eq!(
            model.supported_thinking_levels(),
            [Minimal, Low, Medium, Xhigh]
        );
        assert_eq!(model.clamp_thinking_level(High), Medium);
        assert_eq!(model.clamp_thinking_level(Off), Minimal);
        model.reasoning = false;
        assert_eq!(model.supported_thinking_levels(), [Off]);
        assert_eq!(model.clamp_thinking_level(Xhigh), Off);
    }
}
