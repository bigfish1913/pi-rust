//! Mirrors `packages/agent/src/harness/compaction/compaction.ts` — the core
//! compaction pipeline: `prepare_compaction` (cut-point selection + virtual
//! retained-tail re-injection + file-op extraction), `compact` (split-turn TWO
//! LLM calls, invariant §10), `complete_simple_with_retries` (standalone
//! summary request, `CacheRetention::None` + fresh `session_id`), the
//! summarization prompts, `combine_usage`, and the `CompactionError` type.
//!
//! v1 divergences from TS (recorded for review):
//! - **`complete_simple` source.** TS `Models.completeSimple` is a higher-level
//!   helper; pi-ai has only `Provider::stream_simple`. `complete_simple_with_ret
//!   ries` is built over `Provider::stream_simple` + `stream.result()` — the
//!   faithful equivalent, one provider per call. The harness (M5f) resolves
//!   which provider serves the summarization model and passes it in.
//! - **`retry_assistant_call`.** pi-ai has only HTTP-level
//!   `retry_provider_request` (anthropic). This module ports a compaction-local
//!   AssistantMessage-level retry mirroring `retryAssistantCall`'s shape
//!   (abort-terminal, success-fast, exponential backoff, sleep honors the
//!   cancellation token, abort-during-sleep normalized to an aborted message).
//!   The classifier recognizes HTTP statuses and typed SSE body read failures,
//!   with a conservative substring port of the TS table for unstructured errors.
//! - **Retry callbacks** (`onRetryScheduled`/`onRetryAttemptStart`/
//!   `onRetryFinished`) are omitted in v1 (telemetry-only in TS); the harness
//!   can add a trait-hook sink later without changing the call shape.
//! - **`build_session_context`** is a minimal port (in `tokens.rs`) pulled
//!   forward from M5f; M5f's Session facade will own/expand it.

use std::sync::Arc;
use std::time::Duration;

use rpi_agent::message::AgentMessage;
use rpi_ai::types::{
    AssistantMessage, Content, Context, Message, StopReason, Usage, UserContent, UserMessage,
};
use rpi_ai::{CacheRetention, Model, Provider, SimpleStreamOptions, ThinkingLevel};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::compaction::cut_point::{find_cut_point, limit_tail_bytes};
use crate::compaction::tokens::{
    build_session_context, compute_file_lists, create_file_ops, estimate_context_tokens,
    extract_file_ops_from_message, format_file_operations, serialize_conversation, FileOperations,
};
use crate::messages::convert_to_llm;
use crate::messages::{create_branch_summary_message, create_compaction_summary_message};
use crate::session::types::{Entry, EntryBase, MessageEntry};
use crate::types::{CompactionSettings, RetryPolicy};

// ---------------------------------------------------------------------------
// Prompts — verbatim from compaction.ts
// ---------------------------------------------------------------------------

pub const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

const SUMMARIZATION_PROMPT: &str = "The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.\n\nUse this EXACT format:\n\n## Goal\n[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]\n\n## Constraints & Preferences\n- [Any constraints, preferences, or requirements mentioned by user]\n- [Or \"(none)\" if none were mentioned]\n\n## Progress\n### Done\n- [x] [Completed tasks/changes]\n\n### In Progress\n- [ ] [Current work]\n\n### Blocked\n- [Issues preventing progress, if any]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale]\n\n## Next Steps\n1. [Ordered list of what should happen next]\n\n## Critical Context\n- [Any data, examples, or references needed to continue]\n- [Or \"(none)\" if not applicable]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

const UPDATE_SUMMARIZATION_PROMPT: &str = "The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\nUpdate the existing structured summary with new information. RULES:\n- PRESERVE all existing information from the previous summary\n- ADD new progress, decisions, and context from the new messages\n- UPDATE the Progress section: move items from \"In Progress\" to \"Done\" when completed\n- UPDATE \"Next Steps\" based on what was accomplished\n- PRESERVE exact file paths, function names, and error messages\n- If something is no longer relevant, you may remove it\n\nUse this EXACT format:\n\n## Goal\n[Preserve existing goals, add new ones if the task expanded]\n\n## Constraints & Preferences\n- [Preserve existing, add new ones discovered]\n\n## Progress\n### Done\n- [x] [Include previously done items AND newly completed items]\n\n### In Progress\n- [ ] [Current work - update based on progress]\n\n### Blocked\n- [Current blockers - remove if resolved]\n\n## Key Decisions\n- **[Decision]**: [Brief rationale] (preserve all previous, add new)\n\n## Next Steps\n1. [Update based on current state]\n\n## Critical Context\n- [Preserve important context, add new if needed]\n\nKeep each section concise. Preserve exact file paths, function names, and error messages.";

const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = "This is the PREFIX of a turn that was too large to keep. The SUFFIX (recent work) is retained.\n\nSummarize the prefix to provide context for the retained suffix:\n\n## Original Request\n[What did the user ask for in this turn?]\n\n## Early Progress\n- [Key decisions and work done in the prefix]\n\n## Context for Suffix\n- [Information needed to understand the retained recent work]\n\nBe concise. Focus on what's needed to understand the kept suffix.";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// `CompactionError` code. Mirrors TS `"aborted" | "summarization_failed"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionErrorCode {
    Aborted,
    SummarizationFailed,
}

impl CompactionErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            CompactionErrorCode::Aborted => "aborted",
            CompactionErrorCode::SummarizationFailed => "summarization_failed",
        }
    }
}

/// Mirrors TS `CompactionError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionError {
    pub code: CompactionErrorCode,
    pub message: String,
}

impl CompactionError {
    pub fn aborted(message: impl Into<String>) -> Self {
        Self {
            code: CompactionErrorCode::Aborted,
            message: message.into(),
        }
    }
    pub fn summarization_failed(message: impl Into<String>) -> Self {
        Self {
            code: CompactionErrorCode::SummarizationFailed,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for CompactionError {}

// ---------------------------------------------------------------------------
// Results / preparation
// ---------------------------------------------------------------------------

/// File-operation details stored on generated compaction entries. Mirrors TS
/// `CompactionDetails`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionDetails {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

/// Generated compaction data ready to be persisted as a compaction entry.
/// Mirrors TS `CompactResult<T>`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactResult {
    pub summary: String,
    pub tokens_before: i64,
    pub usage: Option<Usage>,
    pub retained_tail: Vec<AgentMessage>,
    pub details: Option<CompactionDetails>,
}

/// Prepared inputs for a compaction run. Mirrors TS `CompactionPreparation`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPreparation {
    pub messages_to_summarize: Vec<AgentMessage>,
    pub turn_prefix_messages: Vec<AgentMessage>,
    pub retained_tail: Vec<AgentMessage>,
    pub is_split_turn: bool,
    pub tokens_before: i64,
    pub previous_summary: Option<String>,
    pub file_ops: FileOperations,
    pub settings: CompactionSettings,
}

/// Provider/model/etc. needed for the standalone summarization LLM call(s).
/// Consolidates the `models, model, signal, customInstructions, thinkingLevel,
/// retry` TS args into one struct so `compact`/`generate_*` stay readable.
#[derive(Clone)]
pub struct CompactionLlmOptions {
    pub provider: Arc<dyn Provider>,
    pub model: Model,
    pub api_key: Option<String>,
    pub signal: CancellationToken,
    pub thinking_level: Option<ThinkingLevel>,
    pub retry: Option<RetryPolicy>,
    pub custom_instructions: Option<String>,
    /// Pinned request controls, including total and stream idle timeouts.
    pub stream_options: crate::types::AgentHarnessStreamOptions,
}

// ---------------------------------------------------------------------------
// Entry → message helpers — mirrors getMessageFromEntry{,ForCompaction}
// ---------------------------------------------------------------------------

/// `getMessageFromEntry`. `message` → its message; `branch_summary` → a
/// branch-summary message; `compaction` → a compaction-summary message; else
/// `None`.
pub fn get_message_from_entry(entry: &Entry) -> Option<AgentMessage> {
    match entry {
        Entry::Message(m) => Some(m.message.clone()),
        Entry::BranchSummary(b) => Some(create_branch_summary_message(
            &b.summary,
            &b.from_id,
            b.base.timestamp,
        )),
        Entry::Compaction(c) => Some(create_compaction_summary_message(
            &c.summary,
            c.tokens_before,
            c.base.timestamp,
        )),
        _ => None,
    }
}

/// `getMessageFromEntryForCompaction` — compaction entries are not summarized
/// (they ARE the summary), so skip them.
pub fn get_message_from_entry_for_compaction(entry: &Entry) -> Option<AgentMessage> {
    if matches!(entry, Entry::Compaction(_)) {
        return None;
    }
    get_message_from_entry(entry)
}

/// The timestamp carried by an `AgentMessage` (each variant stores one).
fn agent_message_timestamp(message: &AgentMessage) -> i64 {
    match message {
        AgentMessage::User(u) => u.timestamp,
        AgentMessage::Assistant(a) => a.timestamp,
        AgentMessage::ToolResult(t) => t.timestamp,
        AgentMessage::Custom(c) => c.timestamp,
    }
}

// ---------------------------------------------------------------------------
// extractFileOperations — seeds from prev compaction details + summarized msgs
// ---------------------------------------------------------------------------

/// `extractFileOperations`. Seeds `read`/`edited` from a previous compaction's
/// `details` (so file lists accumulate across compactions), then extracts from
/// each summarized assistant message.
pub fn extract_file_operations(
    messages: &[AgentMessage],
    entries: &[Entry],
    prev_compaction_index: Option<usize>,
) -> FileOperations {
    let mut ops = create_file_ops();
    if let Some(i) = prev_compaction_index {
        if let Some(Entry::Compaction(c)) = entries.get(i) {
            if let Some(details) = &c.details {
                if let Some(arr) = details.get("readFiles").and_then(|v| v.as_array()) {
                    for f in arr {
                        if let Some(s) = f.as_str() {
                            ops.read.insert(s.to_string());
                        }
                    }
                }
                if let Some(arr) = details.get("modifiedFiles").and_then(|v| v.as_array()) {
                    for f in arr {
                        if let Some(s) = f.as_str() {
                            ops.edited.insert(s.to_string());
                        }
                    }
                }
            }
        }
    }
    for msg in messages {
        extract_file_ops_from_message(msg, &mut ops);
    }
    ops
}

// ---------------------------------------------------------------------------
// prepareCompaction
// ---------------------------------------------------------------------------

/// Prepare session entries for compaction, or `None` when compaction is not
/// applicable (empty path, or last entry is already a compaction). Mirrors
/// `prepareCompaction`.
///
/// The returned `Result` is always `Ok` (TS never errors here), but carries the
/// `CompactionError` type for parity with the TS signature.
pub fn prepare_compaction(
    path_entries: &[Entry],
    settings: CompactionSettings,
) -> Result<Option<CompactionPreparation>, CompactionError> {
    prepare_with_budget(
        path_entries,
        settings,
        rpi_ai::request_budget::max_request_bytes(),
    )
}

pub(crate) fn prepare_with_budget(
    path_entries: &[Entry],
    settings: CompactionSettings,
    max_bytes: usize,
) -> Result<Option<CompactionPreparation>, CompactionError> {
    let mut projected;
    let edited = path_entries
        .iter()
        .rev()
        .take_while(|entry| !matches!(entry, Entry::Compaction(_)))
        .any(crate::session::context_edits::is_edit);
    let usage_invalidated =
        edited && crate::session::context_edits::invalidates_usage(path_entries.iter().rev());
    let path_entries = if edited {
        projected = path_entries.to_vec();
        crate::session::context_edits::project(&mut projected);
        projected.as_slice()
    } else {
        path_entries
    };
    if path_entries.is_empty() {
        return Ok(None);
    }
    if matches!(path_entries.last(), Some(Entry::Compaction(_))) {
        return Ok(None);
    }

    let prev_compaction_index = path_entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, e)| matches!(e, Entry::Compaction(_)))
        .map(|(i, _)| i);

    let (previous_summary, compactable_entries): (Option<String>, Vec<Entry>) =
        match prev_compaction_index {
            Some(i) => {
                let prev = match &path_entries[i] {
                    Entry::Compaction(c) => c.clone(),
                    _ => unreachable!("prev_compaction_index points at a compaction"),
                };
                let prev_summary = prev.summary.clone();
                let prev_id = prev.base.id.clone();
                let prev_seq = prev.base.seq;
                let mut virtual_entries: Vec<Entry> = Vec::with_capacity(prev.retained_tail.len());
                for (idx, message) in prev.retained_tail.iter().enumerate() {
                    let id = format!("{prev_id}:retained:{idx}");
                    let parent_id = if idx == 0 {
                        Some(prev_id.clone())
                    } else {
                        Some(format!("{prev_id}:retained:{}", idx - 1))
                    };
                    let timestamp = agent_message_timestamp(message);
                    virtual_entries.push(Entry::Message(MessageEntry {
                        base: EntryBase {
                            entry_type: "message".into(),
                            id,
                            seq: prev_seq,
                            parent_id,
                            timestamp,
                        },
                        message: message.clone(),
                        terminate: None,
                    }));
                }
                // `…virtualRetainedEntries, ...pathEntries.slice(prevCompactionIndex + 1)`.
                let rest: Vec<Entry> = path_entries[i + 1..].to_vec();
                virtual_entries.extend(rest);
                (Some(prev_summary), virtual_entries)
            }
            None => (None, path_entries.to_vec()),
        };

    let boundary_end = compactable_entries.len();

    // `tokensBefore` uses the ORIGINAL path entries (not compactable), matching
    // TS `buildSessionContext(pathEntries).messages`.
    let context = build_session_context(path_entries);
    let tokens_before = if usage_invalidated {
        super::tokens::estimate_stored_context(&context.messages)
    } else {
        estimate_context_tokens(&context.messages)
    }
    .tokens;

    let cut_point = find_cut_point(
        &compactable_entries,
        0,
        boundary_end,
        settings.keep_recent_tokens,
    );
    // Reserve the other half for the summary, tools, and subsequent turns.
    let cut_point = limit_tail_bytes(&compactable_entries, cut_point, max_bytes / 2);
    let history_end = if cut_point.is_split_turn {
        cut_point
            .turn_start_index
            .expect("is_split_turn ⇒ turn_start_index is Some")
    } else {
        cut_point.first_kept_entry_index
    };

    let mut messages_to_summarize: Vec<AgentMessage> = Vec::new();
    for entry in compactable_entries.iter().take(history_end) {
        if let Some(m) = get_message_from_entry_for_compaction(entry) {
            messages_to_summarize.push(m);
        }
    }

    let mut turn_prefix_messages: Vec<AgentMessage> = Vec::new();
    if cut_point.is_split_turn {
        let turn_start = cut_point
            .turn_start_index
            .expect("is_split_turn ⇒ turn_start_index is Some");
        for entry in compactable_entries
            .iter()
            .take(cut_point.first_kept_entry_index)
            .skip(turn_start)
        {
            if let Some(m) = get_message_from_entry_for_compaction(entry) {
                turn_prefix_messages.push(m);
            }
        }
    }

    let mut retained_tail: Vec<AgentMessage> = Vec::new();
    for entry in compactable_entries
        .iter()
        .skip(cut_point.first_kept_entry_index)
    {
        if let Some(m) = get_message_from_entry_for_compaction(entry) {
            retained_tail.push(m);
        }
    }

    let mut file_ops =
        extract_file_operations(&messages_to_summarize, path_entries, prev_compaction_index);
    if cut_point.is_split_turn {
        for msg in &turn_prefix_messages {
            extract_file_ops_from_message(msg, &mut file_ops);
        }
    }

    Ok(Some(CompactionPreparation {
        messages_to_summarize,
        turn_prefix_messages,
        retained_tail,
        is_split_turn: cut_point.is_split_turn,
        tokens_before,
        previous_summary,
        file_ops,
        settings,
    }))
}

// ---------------------------------------------------------------------------
// completeSimpleWithRetries + retryAssistantCall
// ---------------------------------------------------------------------------

/// `completeSimpleWithRetries`. Summaries are standalone requests: force
/// `CacheRetention::None` and a fresh `session_id` (so a summary never writes a
/// reusable cache entry), then run the call through AssistantMessage-level
/// retry.
pub async fn complete_simple_with_retries(
    provider: Arc<dyn Provider>,
    model: Model,
    context: Context,
    mut options: SimpleStreamOptions,
    retry: Option<RetryPolicy>,
) -> AssistantMessage {
    // Isolate routing + avoid cache writes that cannot be reused.
    options.cache_retention = CacheRetention::None;
    options.session_id = Some(Uuid::now_v7().to_string());
    let signal = options.signal.clone();
    retry_assistant_call(
        move || {
            let provider = Arc::clone(&provider);
            let model = model.clone();
            let context = context.clone();
            let options = options.clone();
            async move {
                let stream = provider.stream_simple(&model, &context, &options).await;
                match stream.result().await {
                    Ok(msg) => msg,
                    Err(_) => AssistantMessage::terminal(
                        model.api.clone(),
                        provider.id().to_string(),
                        model.id.clone(),
                        StopReason::Error,
                        "Summarization stream ended without a terminal event",
                        0,
                    ),
                }
            }
        },
        retry,
        &signal,
    )
    .await
}

/// `combineUsage(first, second)`. `Usage::add` already sums every field
/// (including the optional `cache_write_1h`/`reasoning` with None-as-0
/// semantics + costs); this is the functional wrapper the TS code uses.
pub fn combine_usage(first: &Usage, second: &Usage) -> Usage {
    let mut u = first.clone();
    u.add(second);
    u
}

/// Run a single assistant-producing call with bounded retry on transient
/// errors. Mirrors `retryAssistantCall`: aborts are terminal (never retried);
/// success returns; non-retryable or exhausted returns the final error;
/// otherwise exponential backoff `base_delay_ms * 2^(attempt-1)`, with the
/// sleep honoring `signal` — an abort during sleep is normalized to an aborted
/// `AssistantMessage` (matching TS's `stopReason:"aborted"` normalization).
async fn retry_assistant_call<F, Fut>(
    produce: F,
    retry: Option<RetryPolicy>,
    signal: &CancellationToken,
) -> AssistantMessage
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = AssistantMessage>,
{
    let policy = retry.filter(|p| p.enabled);
    let max_attempts: u32 = policy.as_ref().map(|p| p.max_retries).unwrap_or(0);
    let base_delay_ms: u64 = policy.as_ref().map(|p| p.base_delay_ms).unwrap_or(1000);
    let max_agent_delay_ms: u64 = policy
        .as_ref()
        .map(|p| p.max_agent_delay_ms)
        .unwrap_or(60_000);

    let mut attempt: u32 = 0;
    loop {
        let response = produce().await;

        // Abort: terminal but not successful; never retry.
        if response.stop_reason == StopReason::Aborted {
            return response;
        }
        // Success: non-error, non-abort.
        if response.stop_reason != StopReason::Error {
            return response;
        }
        // Non-retryable or budget exhausted: return the final error.
        if attempt >= max_attempts || !is_retryable_assistant_error(&response) {
            return response;
        }
        attempt += 1;
        let delay_ms = base_delay_ms
            .saturating_mul(1u64 << (attempt - 1))
            .min(max_agent_delay_ms);
        // Sleep honoring cancellation → normalize to aborted.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            _ = signal.cancelled() => {
                let mut aborted = response;
                aborted.stop_reason = StopReason::Aborted;
                aborted.error_message = None;
                return aborted;
            }
        }
    }
}

// Read one JSON value; a gateway may append a cooldown notice.
fn provider_error_json(text: &str) -> Option<serde_json::Value> {
    serde_json::Deserializer::from_str(text)
        .into_iter()
        .next()?
        .ok()
}

const TERMINAL_PROVIDER_CODES: &[&str] = &[
    "authentication_error",
    "invalid_api_key",
    "invalid_token",
    "permission_error",
    "model_not_found",
];

fn is_terminal_provider_code(code: &str) -> bool {
    TERMINAL_PROVIDER_CODES
        .iter()
        .any(|terminal| code.eq_ignore_ascii_case(terminal))
}

fn has_terminal_provider_code(error: &serde_json::Value) -> bool {
    let error = error.get("error").unwrap_or(error);
    ["code", "type"].iter().any(|field| {
        error[*field]
            .as_str()
            .is_some_and(is_terminal_provider_code)
    })
}

struct WrappedProviderError {
    status: u16,
    /// Exactly two non-empty tag segments: `[provider/model]`.
    exact_provider_model: bool,
    json: Option<serde_json::Value>,
}

fn wrapped_provider_error(text: &str) -> Option<WrappedProviderError> {
    // The envelope locates the payload; its bracketed status is not a general
    // retry signal.
    let (tag, rest) = text.strip_prefix('[')?.split_once("] [")?;
    let (provider, model) = tag.split_once('/')?;
    if provider.is_empty()
        // Routers can name a model as vendor/model. Keep rejecting
        // malformed envelopes with empty segments.
        || model.split('/').any(str::is_empty)
        || tag.contains(['[', ']'])
        || tag.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (status, payload) = rest.split_once("]:")?;
    let status = status.parse::<u16>().ok()?;
    Some(WrappedProviderError {
        status,
        exact_provider_model: !model.contains('/'),
        json: provider_error_json(payload),
    })
}

fn is_terminal_provider_error(message: &str) -> bool {
    let body = if let Some((code, body)) = message
        .strip_prefix("provider error [")
        .and_then(|rest| rest.split_once("]: "))
    {
        if is_terminal_provider_code(code) {
            return true;
        }
        body
    } else if let Some(rest) = message.strip_prefix("http error ") {
        let Some((status, body)) = rest.split_once(": ") else {
            return false;
        };
        if status.parse::<u16>().is_err() {
            return false;
        }
        body
    } else {
        message.strip_prefix("sse error: ").unwrap_or(message)
    };
    let json = provider_error_json(body);
    if json.as_ref().is_some_and(has_terminal_provider_code) {
        return true;
    }
    let inner = json
        .as_ref()
        .and_then(|error| {
            error
                .pointer("/error/message")
                .or_else(|| error.get("message"))
        })
        .and_then(serde_json::Value::as_str)
        .unwrap_or(body);
    wrapped_provider_error(inner).is_some_and(|wrapped| {
        wrapped
            .json
            .as_ref()
            .is_some_and(has_terminal_provider_code)
            // A code-less auth failure in the exact `[provider/model] [401|403]:`
            // envelope at the start of the message is terminal too; widened
            // tags still need an explicit terminal code.
            || (wrapped.exact_provider_model && matches!(wrapped.status, 401 | 403))
    })
}

/// Classify HTTP statuses, pre-header transport and SSE body read failures. Use
/// transient text heuristics for unstructured errors. Quota, billing, and
/// explicit terminal provider errors take precedence over retryable statuses.
pub fn is_retryable_assistant_error(message: &AssistantMessage) -> bool {
    if rpi_ai::overflow::explicit_overflow(message) {
        return false;
    }
    if message.stop_reason != StopReason::Error {
        return false;
    }
    let Some(msg) = &message.error_message else {
        return false;
    };
    if msg.starts_with("Extension rejected request: ") {
        return false;
    }
    let lower = msg.to_lowercase();
    const NON_RETRYABLE: &[&str] = &[
        "gousagelimiterror",
        "freeusagelimiterror",
        "monthly usage limit reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
        "oauth access token has expired",
        "re-authenticate",
        "invalid x-api-key",
    ];
    if NON_RETRYABLE.iter().any(|p| lower.contains(p)) || is_terminal_provider_error(msg) {
        return false;
    }
    if let Some(retryable) = rpi_ai::AiError::http_status_retryability(msg)
        .or_else(|| rpi_ai::AiError::http_transport_retryability(msg))
        .or_else(|| rpi_ai::AiError::sse_body_retryability(msg))
    {
        return retryable;
    }
    // A provider whose final tool-call arguments are not valid JSON failed
    // before any tool ran; the request itself was accepted and can be retried.
    // Checked after quota/terminal classification so those keep precedence.
    if msg.starts_with("Invalid final tool arguments") {
        return true;
    }
    const RETRYABLE: &[&str] = &[
        "overloaded",
        "rate limit",
        "too many requests",
        "429",
        "500",
        "502",
        "503",
        "504",
        "524",
        "service unavailable",
        "server error",
        "internal error",
        "provider returned error",
        "exceeded request buffer limit while retrying upstream",
        "network error",
        "connection error",
        "connection refused",
        "connection lost",
        "other side closed",
        "fetch failed",
        "getaddrinfo",
        "enotfound",
        "eai_again",
        "upstream connect",
        "reset before headers",
        "socket hang up",
        "socket connection was closed",
        "timed out",
        "timeout",
        "websocket closed",
        "websocket error",
        "ended without",
        "stream ended before message_stop",
        "stream ended before a terminal response event",
        "http2 request did not get a response",
        "retry delay",
        "you can retry your request",
        "try your request again",
        "please retry your request",
        "resourceexhausted",
    ];
    RETRYABLE.iter().any(|p| lower.contains(p))
}

// ---------------------------------------------------------------------------
// generateSummaryWithUsage / generateTurnPrefixSummary
// ---------------------------------------------------------------------------

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `floor(0.8 * reserveTokens)`, capped by `model.max_tokens` when > 0.
fn summary_max_tokens(reserve_tokens: i64, model_max_tokens: u64) -> u64 {
    let reserve = reserve_tokens.max(0) as u64;
    let budget = ((reserve as f64) * 0.8).floor() as u64;
    if model_max_tokens > 0 {
        budget.min(model_max_tokens)
    } else {
        budget
    }
}

/// `floor(0.5 * reserveTokens)`, capped by `model.max_tokens` when > 0.
fn turn_prefix_max_tokens(reserve_tokens: i64, model_max_tokens: u64) -> u64 {
    let reserve = reserve_tokens.max(0) as u64;
    let budget = ((reserve as f64) * 0.5).floor() as u64;
    if model_max_tokens > 0 {
        budget.min(model_max_tokens)
    } else {
        budget
    }
}

/// Build the per-call `SimpleStreamOptions` from the LLM options + a resolved
/// `max_tokens`. Sets `api_key`/`signal`/`max_tokens`/`reasoning` (reasoning
/// only when the model reasons AND a non-`Off` level is set — mirrors TS).
fn build_summary_options(
    opts: &CompactionLlmOptions,
    max_tokens: u64,
) -> Result<SimpleStreamOptions, CompactionError> {
    if max_tokens == 0 {
        return Err(CompactionError::summarization_failed(format!(
            "Compaction reserveTokens must be at least {}",
            crate::types::CompactionModelOverride::MIN_RESERVE_TOKENS
        )));
    }
    let mut o = opts
        .stream_options
        .merge_into(SimpleStreamOptions::default());
    o.api_key = opts.api_key.clone();
    o.signal = opts.signal.clone();
    o.max_tokens = Some(max_tokens);
    if opts.model.reasoning {
        if let Some(tl) = opts.thinking_level {
            if tl != ThinkingLevel::Off {
                o.reasoning = Some(tl);
            }
        }
    }
    Ok(o)
}

// Reject heading-only responses and explicit refusals, not empty sections.
pub(crate) fn validate_summary(text: &str) -> Result<(), CompactionError> {
    let content = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            if line.is_empty() {
                return false;
            }
            let rest = line.trim_start_matches('#');
            let hashes = line.len() - rest.len();
            !(matches!(hashes, 1..=6) && (rest.is_empty() || rest.starts_with([' ', '\t'])))
        })
        .collect::<Vec<_>>()
        .join("\n");
    if content.is_empty() {
        return Err(CompactionError::summarization_failed(
            "Summarization returned only headings",
        ));
    }
    // A real summary may itself describe a missing-history bug. Only
    // classify the whole response as a refusal when every statement is
    // one, regardless of how often the model repeated itself.
    let lower = content.to_ascii_lowercase();
    let refused = lower.lines().all(claims_absent_history)
        || claims_absent_history(&lower.split_whitespace().collect::<Vec<_>>().join(" "));
    if refused {
        return Err(CompactionError::summarization_failed(
            "Summary claims there was no history to summarize",
        ));
    }
    Ok(())
}

fn claims_absent_history(line: &str) -> bool {
    let mut statements = line
        .split(['.', '!', '?', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .peekable();
    statements.peek().is_some() && statements.all(is_missing_history_statement)
}

fn is_missing_history_statement(body: &str) -> bool {
    let body = body.trim_matches(|c: char| "-* ".contains(c));
    let body = body.strip_prefix("sorry,").unwrap_or(body).trim();
    let body = body
        .strip_prefix("there is ")
        .or_else(|| body.strip_prefix("there are "))
        .unwrap_or(body);
    let body = body.strip_prefix("the ").unwrap_or(body);
    // Explicit claims, not generic negatives about the contents of history.
    [
        "no conversation to summarize",
        "no conversation history to summarize",
        "no conversation provided",
        "no conversation was provided",
        "no conversation history provided",
        "no conversation history was provided",
        "no conversation available",
        "no conversation history available",
        "no messages available to summarize",
        "conversation is empty",
        "conversation history is empty",
        "provided conversation is empty",
        "conversation appears to be empty",
        "provided history appears to be empty",
        "nothing to summarize",
        "nothing to summarise",
        "i don't see any conversation",
        "i do not see any conversation",
        "i haven't received any conversation history to summarize",
        "please provide the conversation",
        "please provide the conversation history",
        "please provide the conversation to summarize",
        "please provide the conversation history to summarize",
        "nothing to summarize from the provided conversation",
    ]
    .contains(&body)
}

/// Bound the serialized summary context, including instructions and the prior
/// summary. Leave room for the provider's envelope. Only the prompt is clipped.
pub(super) fn summary_context(
    messages: &[AgentMessage],
    previous: Option<&str>,
    instructions: &str,
    focus: Option<&str>,
    max_bytes: usize,
) -> Result<Context, CompactionError> {
    use super::bytes::{json_bytes, push_excerpt};
    let timestamp = now_ms();
    let context = |prompt: String| Context {
        system_prompt: Some(SUMMARIZATION_SYSTEM_PROMPT.into()),
        messages: vec![Message::User(UserMessage::new(
            UserContent::Blocks(vec![Content::text(prompt)]),
            timestamp,
        ))],
        tools: Vec::new(),
    };
    let render = |[current, prior, custom]: [(&str, usize, usize); 3]| {
        let mut prompt = String::from("<conversation>\n");
        let append = |out: &mut String, (text, encoded, budget): (&str, usize, usize)| {
            push_excerpt(out, text, encoded, budget);
        };
        append(&mut prompt, current);
        prompt.push_str("\n</conversation>\n\n");
        if previous.is_some() {
            prompt.push_str("<previous-summary>\n");
            append(&mut prompt, prior);
            prompt.push_str("\n</previous-summary>\n\n");
        }
        prompt.push_str(instructions);
        if focus.is_some() {
            prompt.push_str("\n\nAdditional focus: ");
            append(&mut prompt, custom);
        }
        context(prompt)
    };
    let fixed = json_bytes(&render([("", 0, 0); 3]));
    let available = (max_bytes - max_bytes / 5)
        .checked_sub(fixed)
        .filter(|&bytes| bytes >= 128)
        .ok_or_else(|| {
            CompactionError::summarization_failed(
                "Request byte budget too small for summary instructions",
            )
        })?;
    let conversation = serialize_conversation(&convert_to_llm(messages.to_vec()));
    let previous = previous.unwrap_or_default();
    let focus = focus.unwrap_or_default();
    // Subtract the enclosing quotes. Reserve space for each nonempty section,
    // letting the conversation use any space left by shorter sections.
    let [current_len, previous_len, focus_len] =
        [conversation.as_str(), previous, focus].map(|s| json_bytes(s).saturating_sub(2));
    let focus_budget = focus_len.min(
        (available / 4).max(available.saturating_sub(current_len.saturating_add(previous_len))),
    );
    let remaining = available - focus_budget;
    let previous_budget =
        previous_len.min((remaining / 3).max(remaining.saturating_sub(current_len)));
    Ok(render([
        (&conversation, current_len, remaining - previous_budget),
        (previous, previous_len, previous_budget),
        (focus, focus_len, focus_budget),
    ]))
}

/// `generateSummaryWithUsage`. Builds the conversation+prompt user message,
/// calls `complete_simple_with_retries`, maps `aborted`/`error` stop reasons to
/// `CompactionError`. Returns `(text, usage)`.
pub async fn generate_summary_with_usage(
    current_messages: &[AgentMessage],
    reserve_tokens: i64,
    previous_summary: Option<&str>,
    opts: &CompactionLlmOptions,
) -> Result<(String, Usage), CompactionError> {
    let max_tokens = summary_max_tokens(reserve_tokens, opts.model.max_tokens);

    let context = summary_context(
        current_messages,
        previous_summary,
        if previous_summary.is_some() {
            UPDATE_SUMMARIZATION_PROMPT
        } else {
            SUMMARIZATION_PROMPT
        },
        opts.custom_instructions.as_deref(),
        opts.model.request_byte_limit(),
    )?;
    let options = build_summary_options(opts, max_tokens)?;

    let response = complete_simple_with_retries(
        opts.provider.clone(),
        opts.model.clone(),
        context,
        options,
        opts.retry.clone(),
    )
    .await;

    if response.stop_reason == StopReason::Aborted {
        return Err(CompactionError::aborted(
            response
                .error_message
                .as_deref()
                .unwrap_or("Summarization aborted"),
        ));
    }
    if response.stop_reason == StopReason::Error {
        return Err(CompactionError::summarization_failed(format!(
            "Summarization failed: {}",
            response.error_message.as_deref().unwrap_or("Unknown error")
        )));
    }

    let text = Content::text_only(&response.content, "\n");
    if text.trim().is_empty() {
        return Err(CompactionError::summarization_failed(
            "Summarization returned an empty summary",
        ));
    }
    validate_summary(&text)?;
    Ok((text, response.usage))
}

/// `generateTurnPrefixSummary`. Same shape as the history summary but with the
/// turn-prefix prompt, `0.5×reserve` max-tokens, no previous-summary, no custom
/// instructions.
pub async fn generate_turn_prefix_summary(
    messages: &[AgentMessage],
    reserve_tokens: i64,
    opts: &CompactionLlmOptions,
) -> Result<(String, Usage), CompactionError> {
    let max_tokens = turn_prefix_max_tokens(reserve_tokens, opts.model.max_tokens);

    let context = summary_context(
        messages,
        None,
        TURN_PREFIX_SUMMARIZATION_PROMPT,
        None,
        opts.model.request_byte_limit(),
    )?;
    let options = build_summary_options(opts, max_tokens)?;

    let response = complete_simple_with_retries(
        opts.provider.clone(),
        opts.model.clone(),
        context,
        options,
        opts.retry.clone(),
    )
    .await;

    if response.stop_reason == StopReason::Aborted {
        return Err(CompactionError::aborted(
            response
                .error_message
                .as_deref()
                .unwrap_or("Turn prefix summarization aborted"),
        ));
    }
    if response.stop_reason == StopReason::Error {
        return Err(CompactionError::summarization_failed(format!(
            "Turn prefix summarization failed: {}",
            response.error_message.as_deref().unwrap_or("Unknown error")
        )));
    }

    let text = Content::text_only(&response.content, "\n");
    if text.trim().is_empty() {
        return Err(CompactionError::summarization_failed(
            "Turn prefix summarization returned an empty summary",
        ));
    }
    validate_summary(&text)?;
    Ok((text, response.usage))
}

// ---------------------------------------------------------------------------
// compact — split-turn TWO LLM calls (invariant §10)
// ---------------------------------------------------------------------------

/// `compact`. Generates the compaction summary from a preparation. Split-turn
/// with a non-empty turn prefix → TWO LLM calls (history @ 0.8×reserve, turn
/// prefix @ 0.5×reserve) concatenated as `"{history}\n\n---\n\n**Turn Context
/// (split turn):**\n\n{turnPrefix}"`; otherwise a single history call. Appends
/// `format_file_operations`. Returns `CompactResult`.
pub async fn compact(
    preparation: &CompactionPreparation,
    opts: &CompactionLlmOptions,
) -> Result<CompactResult, CompactionError> {
    let (summary, usage) =
        if preparation.is_split_turn && !preparation.turn_prefix_messages.is_empty() {
            let (history_text, history_usage) = if preparation.messages_to_summarize.is_empty()
                && preparation.previous_summary.is_none()
            {
                ("No prior history.".to_string(), None)
            } else {
                let (t, u) = generate_summary_with_usage(
                    &preparation.messages_to_summarize,
                    preparation.settings.reserve_tokens,
                    preparation.previous_summary.as_deref(),
                    opts,
                )
                .await?;
                (t, Some(u))
            };
            let (turn_text, turn_usage) = generate_turn_prefix_summary(
                &preparation.turn_prefix_messages,
                preparation.settings.reserve_tokens,
                opts,
            )
            .await?;
            let combined =
                format!("{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_text}");
            let combined_usage = match history_usage {
                Some(hu) => Some(combine_usage(&hu, &turn_usage)),
                None => Some(turn_usage),
            };
            (combined, combined_usage)
        } else {
            let (t, u) = generate_summary_with_usage(
                &preparation.messages_to_summarize,
                preparation.settings.reserve_tokens,
                preparation.previous_summary.as_deref(),
                opts,
            )
            .await?;
            (t, Some(u))
        };

    Ok(finish(preparation, summary, usage))
}

/// The host owns the cut, accounting and file metadata for both paths.
pub(crate) fn custom_summary(
    preparation: &CompactionPreparation,
    summary: String,
) -> Result<CompactResult, CompactionError> {
    validate_summary(&summary)?;
    Ok(finish(preparation, summary, None))
}

fn finish(
    preparation: &CompactionPreparation,
    summary: String,
    usage: Option<Usage>,
) -> CompactResult {
    let (read_files, modified_files) = compute_file_lists(&preparation.file_ops);
    let file_ops_text = format_file_operations(&read_files, &modified_files);
    let summary = format!("{summary}{file_ops_text}");

    CompactResult {
        summary,
        tokens_before: preparation.tokens_before,
        usage,
        retained_tail: preparation.retained_tail.clone(),
        details: Some(CompactionDetails {
            read_files,
            modified_files,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::types::EntryBase;

    #[test]
    fn compaction_inherits_total_and_idle_timeouts() {
        let provider =
            rpi_ai::providers::faux::FauxProvider::new(rpi_ai::providers::faux::FauxScript::new());
        let opts = CompactionLlmOptions {
            model: provider.default_model().clone(),
            provider,
            api_key: None,
            signal: CancellationToken::new(),
            thinking_level: None,
            retry: None,
            custom_instructions: None,
            stream_options: crate::types::AgentHarnessStreamOptions {
                timeout: Some(Duration::from_secs(30)),
                stream_idle_timeout: Some(Duration::ZERO),
                ..Default::default()
            },
        };
        let options = build_summary_options(&opts, 42).unwrap();
        assert_eq!(options.request_timeout(), Duration::from_secs(30));
        assert_eq!(options.stream_idle_timeout(), None);
        assert_eq!(options.max_tokens, Some(42));
    }

    #[tokio::test]
    async fn summary_respects_smaller_model_limit_before_dispatch() {
        use rpi_ai::providers::faux::{FauxProvider, FauxScript};
        let provider = FauxProvider::new(FauxScript::new().with_text("unexpected"));
        let mut model = provider.default_model().clone();
        model.input_limits = Some(rpi_ai::model::ModelInputLimits {
            max_request_bytes: Some(128),
            ..Default::default()
        });
        let opts = CompactionLlmOptions {
            model,
            provider,
            api_key: None,
            signal: CancellationToken::new(),
            thinking_level: None,
            retry: None,
            custom_instructions: None,
            stream_options: Default::default(),
        };
        for error in [
            generate_summary_with_usage(&[], 512, None, &opts)
                .await
                .unwrap_err(),
            generate_turn_prefix_summary(&[], 512, &opts)
                .await
                .unwrap_err(),
        ] {
            assert!(error.message.contains("byte budget too small"), "{error:?}");
        }
    }

    #[tokio::test]
    async fn empty_turn_prefix_summary_fails() {
        use rpi_ai::providers::faux::{FauxProvider, FauxScript};

        let provider = FauxProvider::new(FauxScript::new().with_text(" \n"));
        let opts = CompactionLlmOptions {
            model: provider.default_model().clone(),
            provider,
            api_key: None,
            signal: CancellationToken::new(),
            thinking_level: None,
            retry: None,
            custom_instructions: None,
            stream_options: Default::default(),
        };
        let error = generate_turn_prefix_summary(&[], 512, &opts)
            .await
            .unwrap_err();
        assert_eq!(
            error.message,
            "Turn prefix summarization returned an empty summary"
        );
    }

    fn user_msg(text: &str, seq: u64) -> Entry {
        Entry::Message(MessageEntry {
            base: EntryBase {
                entry_type: "message".into(),
                id: format!("e{seq}"),
                seq,
                parent_id: None,
                timestamp: seq as i64,
            },
            message: AgentMessage::User(UserMessage::new(
                UserContent::Text(text.into()),
                seq as i64,
            )),
            terminate: None,
        })
    }

    #[test]
    fn byte_cut_recompacts_retained_images_without_mutating_history() {
        let image = Content::Image(rpi_ai::types::ImageContent {
            kind: Default::default(),
            data: "A".repeat(4096).into(),
            mime_type: "image/png".into(),
        });
        let previous = Entry::Compaction(crate::session::types::CompactionEntry {
            base: EntryBase {
                entry_type: "compaction".into(),
                id: "prev".into(),
                seq: 1,
                parent_id: None,
                timestamp: 1,
            },
            summary: "Prior work".into(),
            retained_tail: vec![AgentMessage::User(UserMessage::new(
                UserContent::Blocks(vec![image]),
                0,
            ))],
            tokens_before: 42,
            details: None,
            usage: None,
        });
        let path = [previous, user_msg("next", 2)];
        let original = path.clone();
        let prep = prepare_with_budget(&path, CompactionSettings::default(), 5000)
            .unwrap()
            .unwrap();
        assert_eq!(prep.previous_summary.as_deref(), Some("Prior work"));
        assert_eq!(prep.messages_to_summarize.len(), 1);
        let summary_input = serialize_conversation(&convert_to_llm(prep.messages_to_summarize));
        assert_eq!(summary_input, "[User]: [Image omitted from summary input]");
        assert_eq!(
            prep.retained_tail,
            vec![path[1].as_message().unwrap().clone()]
        );
        assert_eq!(path, original);
    }

    #[test]
    fn summary_context_bounds_all_escaped_sections_and_preserves_both_ends() {
        let body = "\0\n\"\\😃".repeat(2000);
        let message = AgentMessage::User(UserMessage::new(format!("start{body}end"), 0));
        let prior = format!("old{body}prior-end");
        let focus = format!("focus{body}focus-end");
        let messages = [message];
        let ctx = summary_context(
            &messages,
            Some(&prior),
            UPDATE_SUMMARIZATION_PROMPT,
            Some(&focus),
            4096,
        )
        .unwrap();
        assert!(serde_json::to_vec(&ctx).unwrap().len() <= 4096 - 4096 / 5);
        let Message::User(u) = &ctx.messages[0] else {
            panic!()
        };
        let UserContent::Blocks(blocks) = &u.content else {
            panic!()
        };
        let text = Content::text_only(blocks, "");
        for part in [
            "[User]: start",
            "end\n</conversation>",
            "<previous-summary>\nold",
            "prior-end\n</previous-summary>",
            UPDATE_SUMMARIZATION_PROMPT,
            "Additional focus: focus",
            "focus-end",
            "[... omitted ...]",
        ] {
            assert!(text.contains(part), "missing {part}");
        }
        let prefix = summary_context(
            &messages,
            None,
            TURN_PREFIX_SUMMARIZATION_PROMPT,
            None,
            2048,
        )
        .unwrap();
        assert!(serde_json::to_vec(&prefix).unwrap().len() <= 2048 - 2048 / 5);
        assert!(summary_context(&messages, None, SUMMARIZATION_PROMPT, None, 128).is_err());
    }

    #[test]
    fn prepare_compaction_empty_is_none() {
        let r = prepare_compaction(&[], CompactionSettings::default()).unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn prepare_compaction_last_is_compaction_is_none() {
        let entries = vec![user_msg("hi", 1)];
        let compaction = Entry::Compaction(crate::session::types::CompactionEntry {
            base: EntryBase {
                entry_type: "compaction".into(),
                id: "c1".into(),
                seq: 2,
                parent_id: Some("e1".into()),
                timestamp: 2,
            },
            summary: "s".into(),
            retained_tail: Vec::new(),
            tokens_before: 10,
            details: None,
            usage: None,
        });
        let r = prepare_compaction(
            &[entries[0].clone(), compaction],
            CompactionSettings::default(),
        )
        .unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn prepare_compaction_single_user_returns_some_with_empty_summarize() {
        // One user message, small keep_recent — no history to summarize.
        let entries = vec![user_msg("hi", 1)];
        let settings = CompactionSettings {
            enabled: true,
            reserve_tokens: 1000,
            keep_recent_tokens: 10,
        };
        let p = prepare_compaction(&entries, settings).unwrap().unwrap();
        assert!(p.messages_to_summarize.is_empty());
        assert!(p
            .retained_tail
            .iter()
            .any(|m| matches!(m, AgentMessage::User(u) if u.content.as_text()==Some("hi"))));
        assert!(!p.is_split_turn);
    }

    #[test]
    fn combine_usage_sums_fields() {
        let a = Usage {
            input: 10,
            output: 5,
            cache_read: 1,
            cache_write: 2,
            cache_write_1h: Some(3),
            reasoning: None,
            total_tokens: 18,
            cost: rpi_ai::types::UsageCost {
                input: 1.0,
                output: 2.0,
                cache_read: 0.5,
                cache_write: 0.25,
                total: 3.75,
            },
        };
        let b = Usage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: None,
            reasoning: Some(4),
            total_tokens: 2,
            cost: rpi_ai::types::UsageCost {
                input: 0.1,
                output: 0.2,
                cache_read: 0.0,
                cache_write: 0.0,
                total: 0.3,
            },
        };
        let c = combine_usage(&a, &b);
        assert_eq!(c.input, 11);
        assert_eq!(c.output, 6);
        assert_eq!(c.cache_write_1h, Some(3));
        assert_eq!(c.reasoning, Some(4));
        assert_eq!(c.total_tokens, 20);
        assert!((c.cost.total - 4.05).abs() < 1e-9);
    }

    #[test]
    fn extract_file_operations_seeds_from_prev_compaction_details() {
        let details = serde_json::json!({"readFiles": ["/r"], "modifiedFiles": ["/m"]});
        let compaction = Entry::Compaction(crate::session::types::CompactionEntry {
            base: EntryBase {
                entry_type: "compaction".into(),
                id: "c1".into(),
                seq: 1,
                parent_id: None,
                timestamp: 1,
            },
            summary: "s".into(),
            retained_tail: Vec::new(),
            tokens_before: 0,
            details: Some(details),
            usage: None,
        });
        let ops = extract_file_operations(&[], &[compaction], Some(0));
        assert!(ops.read.contains("/r"));
        assert!(ops.edited.contains("/m"));
    }

    #[test]
    fn malformed_final_tool_arguments_are_retryable() {
        let error = |text: &str| {
            let mut message = AssistantMessage::empty(rpi_ai::types::Api::Faux, "p", "m", 0);
            message.stop_reason = StopReason::Error;
            message.error_message = Some(text.to_string());
            message
        };
        for text in [
            "Invalid final tool arguments: EOF while parsing a string at line 1 column 13332",
            "Invalid final tool arguments: expected value at line 1 column 1",
            "Invalid final tool arguments in OpenAI Responses",
        ] {
            assert!(is_retryable_assistant_error(&error(text)), "{text}");
        }
        // Quota and terminal provider errors keep precedence over the
        // malformed-arguments prefix so a retry cannot become a retry storm.
        assert!(!is_retryable_assistant_error(&error(
            "Invalid final tool arguments: insufficient_quota"
        )));
        assert!(!is_retryable_assistant_error(&error(
            "Extension rejected request: Invalid final tool arguments"
        )));
    }

    /// A host error that fails a turn closed so a recorded tool call cannot run
    /// must never be retried automatically: a retry asks a remote agent to run
    /// the turn again. A transient-looking error stays retryable.
    #[test]
    fn recorded_call_fail_closed_errors_are_not_retryable() {
        let error = |text: &str| {
            let mut message = AssistantMessage::empty(rpi_ai::types::Api::Faux, "p", "m", 0);
            message.stop_reason = StopReason::Error;
            message.error_message = Some(text.to_string());
            message
        };
        // These mirror the fixed fail-closed texts in rpi-extensions (provider.rs)
        // and rpi-plugin-sdk (provider.rs), which have exact-text tests there.
        let texts = [
            "a recorded call has no id",
            "two recorded calls share an id",
            "the call is missing",
            "the call is repeated",
            "its name or arguments changed",
            "its recording differs",
        ]
        .map(|reason| {
            format!("plugin provider final message drops a recorded tool call: {reason}")
        });
        let sdk = "host does not support recorded tool calls".to_string();
        for text in texts.iter().chain([&sdk]) {
            assert!(!is_retryable_assistant_error(&error(text)), "{text}");
        }
        assert!(is_retryable_assistant_error(&error(
            "503 service unavailable"
        )));
        // Diagnostic booleans must not accidentally match the retry keyword
        // classifier: "timed_out=false" is not a timeout, and ConnectionRefused
        // must not become a retry storm that delays settlement.
        let refused = "http error: http transport error (connect=true, timed_out=false, request=true, body=false): error sending request; io_kind=ConnectionRefused, os_error=Some(61)";
        assert!(!is_retryable_assistant_error(&error(refused)), "{refused}");
        let timed_out = "http error: http transport error (connect=false, timed_out=true, request=true, body=false): operation timed out";
        assert!(
            is_retryable_assistant_error(&error(timed_out)),
            "{timed_out}"
        );
    }

    #[test]
    fn pre_header_transport_errors_use_flags_after_terminal_checks() {
        let mut message = AssistantMessage::empty(rpi_ai::types::Api::Faux, "p", "m", 0);
        message.stop_reason = StopReason::Error;
        for (flags, detail, retryable) in [
            (
                "connect=false, timed_out=true, request=true, body=false",
                "error sending request",
                true,
            ),
            (
                "connect=false, timed_out=false, request=true, body=false",
                "error sending request",
                true,
            ),
            (
                "connect=false, timed_out=false, request=true, body=false",
                "error sending request; io_kind=ConnectionReset, os_error=Some(104)",
                true,
            ),
            (
                "connect=true, timed_out=true, request=true, body=false",
                "error sending request",
                true,
            ),
            (
                "connect=true, timed_out=false, request=true, body=false",
                "error sending request",
                false,
            ),
            (
                "connect=false, timed_out=false, request=false, body=false",
                "error building request",
                false,
            ),
            (
                "connect=false, timed_out=false, request=true, body=true",
                "error reading body",
                false,
            ),
            (
                "connect=false, timed_out=true, request=true, body=false",
                "insufficient_quota",
                false,
            ),
            (
                "connect=false, timed_out=maybe, request=true, body=false",
                "error sending request",
                false,
            ),
        ] {
            let text = format!("http error: http transport error ({flags}): {detail}");
            message.error_message = Some(text.clone());
            assert_eq!(is_retryable_assistant_error(&message), retryable, "{text}");
        }
    }

    #[test]
    fn provider_http_status_controls_assistant_retries() {
        let mut message = AssistantMessage::empty(rpi_ai::types::Api::Faux, "p", "m", 0);
        message.stop_reason = StopReason::Error;
        for (text, retryable) in [
            (
                "http error 400: partial\n[HTTP error body idle timeout after 1s]",
                false,
            ),
            ("http error 404: model 500 is unavailable", false),
            ("http error 408: request expired", true),
            ("http error 409: conflict", true),
            ("http error 429: insufficient_quota", false),
            ("http error 429: retry after a pause", true),
            ("http error 501: gateway temporarily unavailable", true),
            ("http error 529: gateway refused the request", true),
            ("503 service unavailable", true),
        ] {
            message.error_message = Some(text.into());
            assert_eq!(is_retryable_assistant_error(&message), retryable, "{text}");
        }
    }

    #[test]
    fn terminal_provider_errors_override_retryability() {
        let mut message = AssistantMessage::empty(rpi_ai::types::Api::Faux, "p", "m", 0);
        message.stop_reason = StopReason::Error;
        for (text, retryable) in [
            (
                r#"http error 503: {"error":{"code":"invalid_api_key"}}"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"type":"permission_error"}}"#,
                false,
            ),
            (
                r#"http error 503: {"code":"INVALID_TOKEN"} (reset after 10s)"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [400]: {\"error\":{\"code\":\"model_not_found\"}} (reset after 10m)"}}"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [401]: {\"error\":{\"type\":\"authentication_error\"}}"}}"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"message":"[openrouter/anthropic/claude-sonnet-4] [401]: {\"error\":{\"type\":\"authentication_error\"}}"}}"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"message":"[openrouter/anthropic/claude-sonnet-4] [429]: {\"error\":{\"type\":\"rate_limit_error\"}}"}}"#,
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider//model] [401]: {\"error\":{\"type\":\"authentication_error\"}}"}}"#,
                true,
            ),
            ("provider error [authentication_error]: server error", false),
            (
                r#"provider error [sse_error]: {"error":{"type":"authentication_error","message":"server error"}}"#,
                false,
            ),
            (
                r#"sse error: {"error":{"type":"authentication_error","message":"server error"}}"#,
                false,
            ),
            ("http error 503: OAuth access token has expired", false),
            ("http error 503: Re-authenticate to continue", false),
            ("http error 503: Invalid x-api-key", false),
            ("http error 503: service unavailable", true),
            ("http error 529: overloaded", true),
            ("http error 429: rate limit", true),
            (
                "http error 503: upstream unavailable; failed worker IDs [401]",
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [401]: upstream error"}}"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [403]: upstream error"}}"#,
                false,
            ),
            ("[provider/model] [401]: upstream error", false),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [403]: {\"error\":{\"type\":\"rate_limit_error\"}}"}}"#,
                false,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [429]: upstream error"}}"#,
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [503]: upstream error"}}"#,
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [529]: upstream error"}}"#,
                true,
            ),
            ("http error 503: [worker] [401]: upstream error", true),
            (
                "http error 503: [provider/vendor/model] [401]: upstream error",
                true,
            ),
            (
                "http error 503: [provider//model] [401]: upstream error",
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"upstream said [provider/model] [401]: upstream error"}}"#,
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [404]: model_not_found in diagnostics"}}"#,
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"invalid_token in upstream logs","code":"not_invalid_api_key"}}"#,
                true,
            ),
            (
                r#"http error 503: {"error":{"message":"[provider/model] [429]: {\"error\":{\"type\":\"rate_limit_error\"}}"}}"#,
                true,
            ),
        ] {
            message.error_message = Some(text.into());
            assert_eq!(is_retryable_assistant_error(&message), retryable, "{text}");
        }
    }

    #[test]
    fn interrupted_sse_body_errors_are_retryable() {
        let error = |text: &str| {
            let mut message = AssistantMessage::empty(rpi_ai::types::Api::Faux, "p", "m", 0);
            message.stop_reason = StopReason::Error;
            message.error_message = Some(text.to_string());
            message
        };

        assert!(is_retryable_assistant_error(&error(
            "sse error: interrupted sse body: error decoding response body (caused by: error reading a body from connection; end of file before message length reached)"
        )));
        let non_retryable = [
            "error decoding response body",
            "sse error: error reading sse body: malformed framing after timeout-like text",
            "sse error: Could not parse Anthropic SSE event content_block_delta: EOF while parsing a value; data=Unexpected EOF; raw=data: Unexpected EOF",
            "invalid_request_error: messages: field required",
            "sse error: interrupted sse body: quota exceeded",
        ];
        for text in non_retryable {
            assert!(!is_retryable_assistant_error(&error(text)), "{text}");
        }
    }
}
