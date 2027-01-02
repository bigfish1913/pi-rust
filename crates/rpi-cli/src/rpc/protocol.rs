//! Minimal P0 JSONL protocol for the native rpi RPC host.
use serde_json::{json, Value};

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const TOOL_PROGRAM_CHILD_EVENT_MAX_BYTES: usize =
    rpi_harness::session::session::NATIVE_JOURNAL_EVENT_MAX_BYTES;
pub const PI_BASELINE: &str = "1.2.0";

#[allow(dead_code)]
#[derive(Debug, serde::Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptStreamingBehavior {
    Steer,
    FollowUp,
}

impl PromptStreamingBehavior {
    pub fn queue(self) -> rpi_harness::session::types::QueueKind {
        use rpi_harness::session::types::QueueKind;
        match self {
            Self::Steer => QueueKind::Steer,
            Self::FollowUp => QueueKind::FollowUp,
        }
    }
}

/// Payload schema for `Request`. The dispatcher uses the decoded payload for
/// `get_messages` and `stop_run_if_current`. Legacy handlers receive the original JSON.
#[allow(dead_code)]
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Prompt {
        #[serde(flatten)]
        content: PromptPayload,
        #[serde(rename = "streamingBehavior")]
        streaming_behavior: Option<PromptStreamingBehavior>,
    },
    Abort,
    StopRun,
    StopRunIfCurrent {
        #[serde(rename = "runId")]
        run_id: String,
    },
    GetState,
    GetSessionDisplay,
    SetSessionDisplay {
        preference: String,
        enabled: bool,
    },
    GetHttpIdleTimeout,
    SetHttpIdleTimeout {
        millis: u64,
    },
    ConfigureExtensionUi {
        status: Option<bool>,
        draft: Option<bool>,
    },
    PublishEditorDraft {
        text: String,
        cursor: usize,
    },
    GetChangelog {
        all: Option<bool>,
        offset: Option<u64>,
    },
    SetSessionName {
        name: String,
    },
    GetReclaimedDraft {
        #[serde(rename = "batchId")]
        batch_id: Option<String>,
        index: Option<usize>,
        offset: Option<usize>,
    },
    ReleaseReclaimedDrafts {
        #[serde(rename = "batchId")]
        batch_id: String,
    },
    /// Versioned, bounded exact startup resource observations.
    GetResourceState {
        version: Option<u32>,
    },
    /// Read-only prompt provenance: the files the host actually composed into
    /// this session's system prompt, in load order. Carries no payload.
    GetContextFiles,
    GetContextInventory {
        group: String,
        query: Option<String>,
        name: Option<String>,
        revision: Option<String>,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    ReloadResources,
    StartSessionExport {
        format: Option<String>,
    },
    ReadSessionExport {
        #[serde(rename = "exportId")]
        export_id: String,
        offset: u64,
    },
    ReleaseSessionExport {
        #[serde(rename = "exportId")]
        export_id: String,
    },
    GetSessionTree {
        limit: Option<usize>,
        #[serde(rename = "beforeSeq")]
        before_seq: Option<u64>,
    },
    /// Native durable v1 shapes; strict validation belongs to its bounded adapter.
    GetDurableState {
        version: u32,
        #[serde(rename = "runId")]
        run_id: Option<String>,
    },
    /// Explicit scope-bound native execution page; strict cursor validation is shared.
    GetDurableRuns {
        version: u32,
        cursor: Option<Value>,
    },
    DurableMutate {
        version: u32,
        #[serde(rename = "requestId")]
        request_id: String,
        expected: Value,
        action: Value,
        #[serde(rename = "runId")]
        run_id: Option<String>,
    },
    GetDurableRequest {
        version: u32,
        #[serde(rename = "requestId")]
        request_id: String,
    },
    ListPackageCommands,
    InvokePackageCommand {
        command: String,
        args: Option<serde_json::Map<String, Value>>,
    },
    /// List extension slash commands (name and description).
    GetCommands,
    /// List the names of skills loaded in this session.
    GetAvailableSkills,
    /// Invoke an extension handler and return its JSON result as response data.
    /// `command` accepts a registered name with or without a leading slash.
    #[serde(rename = "execute_command")]
    ExecuteExtension {
        command: String,
        #[serde(default)]
        args: String,
    },
    /// Read-only identity snapshot for ToolProgram live reconciliation.
    GetToolProgramBranch,
    /// Read-only snapshot of the current branch's message entries.
    GetMessages(super::message_queries::GetMessagesRequest),
    /// Optional bounded user summaries and transcript windows.
    GetMessageSummaries {
        limit: Option<u64>,
        role: Option<String>,
        #[serde(rename = "beforeId")]
        before_id: Option<String>,
        #[serde(rename = "leafId")]
        leaf_id: Option<String>,
    },
    GetMessageWindow {
        limit: Option<u64>,
        #[serde(rename = "anchorId")]
        anchor_id: Option<String>,
        #[serde(rename = "beforeId")]
        before_id: Option<String>,
        #[serde(rename = "afterId")]
        after_id: Option<String>,
        #[serde(rename = "leafId")]
        leaf_id: Option<String>,
    },
    /// Strict typed queries are validated after stripping only the RPC envelope.
    GetToolProgramChildren,
    GetToolProgramChildPhases,
    GetToolProgramChildBody,
    GetChildAgents,
    GetChildAgentEvents,
    CancelChildAgent,
    GetHistory {
        limit: Option<u64>,
        #[serde(rename = "afterSeq")]
        after_seq: Option<u64>,
        #[serde(rename = "beforeSeq")]
        before_seq: Option<u64>,
    },
    /// Query custom entries on the selected branch. Query validation is shared
    /// with the runtime action (required non-empty `customTypes`; optional
    /// `afterSeq`, `limit`, `order`), after removing the RPC envelope.
    GetSessionBranch,
    /// Append a protocol-neutral custom entry to the current branch.
    AppendEntry {
        #[serde(rename = "customType")]
        custom_type: String,
        data: Option<Value>,
    },
    GetStats,
    GetBranchOverview,
    GetQueue,
    QueuePromptIfCurrent {
        message: String,
        #[serde(rename = "runId")]
        run_id: String,
        #[serde(rename = "deliverAs")]
        deliver_as: PromptStreamingBehavior,
    },
    QueueMessage {
        message: String,
        #[serde(rename = "deliverAs")]
        deliver_as: Option<String>,
    },
    CancelQueued {
        #[serde(rename = "entryId")]
        entry_id: String,
    },
    ClearQueue,
    Navigate {
        #[serde(rename = "targetId")]
        target_id: Option<String>,
    },
    /// Continue the run that recovery left interrupted.
    ResumePending,
    /// Rewrite the model's view of the branch into a summary.
    Compact {
        #[serde(rename = "customInstructions")]
        custom_instructions: Option<String>,
    },
    GetAvailableModels,
    GetAuthStatus,
    LogoutProvider {
        provider: String,
    },
    GetProviderModels {
        api: String,
        #[serde(rename = "baseUrl")]
        base_url: String,
        #[serde(rename = "apiKey")]
        api_key: String,
    },
    TestProviderConfig {
        api: String,
        #[serde(rename = "baseUrl")]
        base_url: String,
        #[serde(rename = "apiKey")]
        api_key: String,
    },
    #[serde(rename = "oauth")]
    OAuth {
        provider: String,
        action: String,
        input: Option<Value>,
    },
    SetApiKey {
        provider: String,
        #[serde(rename = "apiKey")]
        api_key: String,
    },
    SetProviderConfig {
        provider: String,
        api: String,
        #[serde(rename = "baseUrl")]
        base_url: String,
        #[serde(rename = "apiKey")]
        api_key: String,
        #[serde(rename = "modelId")]
        model_id: String,
        #[serde(rename = "modelName")]
        model_name: Option<String>,
        #[serde(rename = "contextWindow")]
        context_window: Option<u64>,
        #[serde(rename = "maxOutputTokens")]
        max_output_tokens: Option<u64>,
        #[serde(rename = "supportsImages")]
        supports_images: Option<bool>,
        reasoning: Option<bool>,
        #[serde(rename = "supportedThinkingLevels")]
        supported_thinking_levels: Option<Vec<rpi_ai::ThinkingLevel>>,
        #[serde(rename = "thinkingLevelMap")]
        thinking_level_map: Option<rpi_ai::ThinkingLevelMap>,
    },
    UpdateProviderConfig {
        provider: String,
        api: String,
        #[serde(rename = "baseUrl")]
        base_url: String,
        #[serde(rename = "apiKey")]
        api_key: Option<String>,
        #[serde(rename = "modelId")]
        model_id: String,
        #[serde(rename = "modelName")]
        model_name: Option<String>,
        #[serde(rename = "contextWindow")]
        context_window: Option<u64>,
        #[serde(rename = "maxOutputTokens")]
        max_output_tokens: Option<u64>,
        #[serde(rename = "supportsImages")]
        supports_images: Option<bool>,
        reasoning: Option<bool>,
        #[serde(rename = "supportedThinkingLevels")]
        supported_thinking_levels: Option<Vec<rpi_ai::ThinkingLevel>>,
        #[serde(rename = "thinkingLevelMap")]
        thinking_level_map: Option<rpi_ai::ThinkingLevelMap>,
    },
    DeleteProviderConfig {
        provider: String,
    },
    SetModel {
        provider: Option<String>,
        #[serde(rename = "modelId")]
        model_id: String,
    },
    GetAvailableThinkingLevels,
    SetModelDefaults {
        provider: Option<String>,
        #[serde(rename = "modelId")]
        model_id: Option<String>,
        #[serde(rename = "thinkingLevel")]
        thinking_level: Option<Value>,
    },
    SetThinkingLevel {
        level: rpi_ai::types::ThinkingLevel,
    },
    ConfigureFileIo {
        #[serde(rename = "readText")]
        read_text: bool,
        #[serde(rename = "writeText")]
        write_text: bool,
    },
    FileIoResponse {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    ConfigureExternalTools {
        tools: Vec<rpi_tools::tools::external::ExternalToolDefinition>,
    },
    // Outcome validation is presence-aware in ExternalTools::respond: Option
    // would conflate explicit null with an absent outcome.
    ExternalToolResponse {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    GetAvailableTools,
    SetActiveTools {
        tools: Vec<String>,
    },
    UiDialogResponse {
        #[serde(rename = "requestId")]
        request_id: String,
        answer: Option<Value>,
        #[serde(default)]
        cancelled: bool,
    },
    SetCompactionSettings {
        enabled: bool,
        #[serde(rename = "reserveTokens")]
        reserve_tokens: Option<i64>,
        #[serde(rename = "keepRecentTokens")]
        keep_recent_tokens: Option<i64>,
    },
    GetCompactionSettings,
    Ping,
    Stop,
}

/// Shape-only deserialization; pixel validation belongs to the owned run worker.
/// Presence, not serde aliases, determines legacy precedence.
#[allow(dead_code)] // Shape-only schema; production dispatch uses the owned raw frame.
#[derive(Debug)]
pub enum PromptPayload {
    Legacy(String),
    Blocks(Vec<Value>),
}
impl<'de> serde::Deserialize<'de> for PromptPayload {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
        let invalid = |error: String| <D::Error as serde::de::Error>::custom(error);
        super::prompt_content::validate_prompt_shape(&value).map_err(invalid)?;
        if let Some(blocks) = value.get("contentBlocks") {
            Ok(Self::Blocks(
                blocks.as_array().expect("validated blocks").clone(),
            ))
        } else {
            Ok(Self::Legacy(
                value
                    .get("message")
                    .or_else(|| value.get("content"))
                    .or_else(|| value.get("prompt"))
                    .and_then(Value::as_str)
                    .expect("validated legacy string")
                    .to_owned(),
            ))
        }
    }
}

pub(crate) const MAX_CLIENT_PROMPT_BYTES: usize = 8192;

pub const SUPPORTED_EVENTS: &[&str] = &[
    "compaction_progress",
    "extension_ui_request",
    "session_entry_committed",
    "external_tool_request",
    "external_tool_request_closed",
    "file_io_request",
    "file_io_request_closed",
    "tool_program_child_begin",
    "tool_program_child_phase",
    "tool_program_child_resync_required",
];

pub const SUPPORTED_COMMANDS: &[&str] = &[
    "get_resource_state",
    "get_context_files",
    "get_context_inventory",
    "get_durable_state",
    "durable_mutate",
    "get_durable_request",
    "get_durable_runs",
    "get_state",
    "get_session_display",
    "set_session_display",
    "get_http_idle_timeout",
    "set_http_idle_timeout",
    "get_changelog",
    "set_session_name",
    "get_commands",
    "get_available_skills",
    "list_package_commands",
    "invoke_package_command",
    "execute_command",
    "get_tool_program_branch",
    "get_messages",
    "get_message_summaries",
    "get_message_window",
    "get_tool_program_children",
    "get_tool_program_child_phases",
    "get_tool_program_child_body",
    "get_history",
    "get_session_tree",
    "start_session_export",
    "read_session_export",
    "release_session_export",
    "get_session_branch",
    "append_entry",
    "get_stats",
    "get_branch_overview",
    "get_queue",
    "queue_message",
    "queue_prompt_if_current",
    "cancel_queued",
    "clear_queue",
    "get_reclaimed_draft",
    "release_reclaimed_drafts",
    "navigate",
    "prompt",
    "resume_pending",
    "compact",
    "abort",
    "stop_run",
    "stop_run_if_current",
    "get_available_models",
    "get_auth_status",
    "logout_provider",
    "get_provider_models",
    "test_provider_config",
    "oauth",
    "set_api_key",
    "set_provider_config",
    "update_provider_config",
    "delete_provider_config",
    "set_model",
    "set_model_defaults",
    "get_available_thinking_levels",
    "set_thinking_level",
    "configure_file_io",
    "file_io_response",
    "configure_external_tools",
    "external_tool_response",
    "get_available_tools",
    "set_active_tools",
    "set_compaction_settings",
    "get_compaction_settings",
    "ui_dialog_response",
    "ping",
    "stop",
];

pub fn response(id: Option<Value>, command: &str, result: Result<Option<Value>, String>) -> Value {
    let mut out = json!({
        "type": "response",
        "command": command,
        "success": result.is_ok(),
        // Keep the original remote-client response fields during the RPC
        // protocol transition. New clients use success/data; older clients
        // still require status/result to deserialize the response.
        "status": if result.is_ok() { "ok" } else { "error" },
    });
    if let Some(id) = id {
        out["id"] = id;
    }
    match result {
        Ok(Some(data)) => {
            out["data"] = data.clone();
            out["result"] = data;
        }
        Ok(None) => {}
        Err(error) => out["error"] = json!(error),
    }
    out
}

pub fn ready(mode: crate::args::RpcMessageUpdates) -> Value {
    json!({
        "type": "ready",
        "protocol": "rpi",
        "piCompatibilityTarget": PI_BASELINE,
        "supportedCommands": SUPPORTED_COMMANDS,
        "supportedEvents": SUPPORTED_EVENTS,
        "promptRunIdVersion": 1,
        "promptContent": super::prompt_content::prompt_capabilities(),
        "fileIO": super::file_io::capabilities(),
        "externalTools": {"maxAppendSystemPromptBytes": MAX_CLIENT_PROMPT_BYTES},
        "durable": crate::native_durable::capabilities(false),
        "toolProgramChildren": {
            "version": 1,
            "summaryCommand": "get_tool_program_children",
            "phaseCommand": "get_tool_program_child_phases",
            "bodyCommand": "get_tool_program_child_body",
            "maxCount": rpi_harness::tool_program_queries::MAX_COUNT,
            "maxPhaseCandidates": rpi_harness::tool_program_queries::MAX_PHASE_CANDIDATES,
            // This bounds the serialized native data page, not the RPC frame:
            // response() duplicates data into result for compatibility.
            "maxResponseBytes": rpi_harness::tool_program_queries::MAX_RESPONSE_BYTES,
            "responseBytesScope": "pageBytes",
            "maxBodyDecodedBytes": rpi_harness::tool_program_body::MAX_PAGE_BYTES,
            "summaryState": "unknown",
            "recovery": "readOnly"
        },
        "toolProgramChildEvents": {
            "version": 1,
            "beginEvent": "tool_program_child_begin",
            "phaseEvent": "tool_program_child_phase",
            "resyncEvent": "tool_program_child_resync_required",
            "sequence": "nativeEntrySeq-v1",
            "delivery": "bestEffortResync",
            "maxEventBytes": TOOL_PROGRAM_CHILD_EVENT_MAX_BYTES
        },
        "toolProgramBranch": {
            "version": 1,
            "command": "get_tool_program_branch",
            "identity": "bindingAndLaneGeneration"
        },
        // Paths only: the composed prompt text and file bodies never leave
        // the host through this read. `frozen` means the list is the one the
        // session was built (or last reloaded) with, not a fresh disk scan.
        "contextFiles": {
            "version": 1,
            "command": "get_context_files",
            "source": "systemPromptProvenance",
            "state": "frozen",
            "changes": "reload-required"
        },
        "semantics": {
            "messageUpdates": mode.as_str(),
            "messageIds": "sessionEntryId-v1",
            "transcriptParentIds": true,
            "promptResponse": "accepted",
            "promptStreamingBehavior": "v1",
            "promptRequireActive": "v1",
            "settlementEvent": "agent_settled",
            "executionLifecycle": "correlated-v1",
            "executionLifecycleOptIn": {
                "environment": super::execution::LIFECYCLE_ENV,
                "value": super::execution::LIFECYCLE_VERSION
            },
            "agentEndIsTerminal": false
        },
        "limits": {"frameBytes": MAX_FRAME_BYTES, "maxConcurrentPrompts": 1},
        "compactionSettings": {
            "command": "set_compaction_settings",
            "getCommand": "get_compaction_settings",
            "changes": "live-and-persisted",
            "scope": "base",
            "field": "compaction.reserveTokens"
        },
        "parityComplete": false
    })
}

/// Only expose capability metadata, never provider credentials or headers.
pub fn model_descriptor(model: &rpi_ai::Model) -> Value {
    let mut descriptor = json!({
        "id": model.id,
        "name": model.name,
        "api": model.api,
        "provider": model.provider,
        "baseUrl": model.base_url,
        "reasoning": model.reasoning,
        "input": model.input,
        "contextWindow": model.context_window,
        "maxTokens": model.max_tokens,
    });
    if model.supported_thinking_levels.is_some() {
        descriptor["supportedThinkingLevels"] = json!(model.supported_thinking_levels());
    }
    descriptor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_reports_only_effective_declared_levels() {
        let mut model = rpi_ai::Model::new("a", "A", rpi_ai::Api::AnthropicMessages, "test", "");
        assert!(model_descriptor(&model)
            .get("supportedThinkingLevels")
            .is_none());
        model.supported_thinking_levels = Some(vec![
            rpi_ai::ThinkingLevel::parse("ultra").unwrap(),
            rpi_ai::ThinkingLevel::Low,
        ]);
        assert_eq!(
            model_descriptor(&model)["supportedThinkingLevels"],
            json!(["off"])
        );
        model.reasoning = true;
        assert_eq!(
            model_descriptor(&model)["supportedThinkingLevels"],
            json!(["low"])
        );
    }

    #[test]
    fn advertised_commands_are_unique() {
        let commands: std::collections::HashSet<_> = SUPPORTED_COMMANDS.iter().collect();
        assert_eq!(commands.len(), SUPPORTED_COMMANDS.len());
    }

    /// The provenance read is advertised as an exact v1 capability whose only
    /// payload is the command name, and it stays a read.
    #[test]
    fn context_files_capability_is_exact_v1_and_payload_free() {
        let ready = ready(crate::args::RpcMessageUpdates::default());
        assert_eq!(
            ready["contextFiles"],
            json!({
                "version": 1,
                "command": "get_context_files",
                "source": "systemPromptProvenance",
                "state": "frozen",
                "changes": "reload-required"
            })
        );
        assert!(SUPPORTED_COMMANDS.contains(&"get_context_files"));
        let request: Request =
            serde_json::from_value(json!({"type": "get_context_files", "id": 1})).unwrap();
        assert!(matches!(request.command, Command::GetContextFiles));
        assert_eq!(request.id, Some(json!(1)));
        // Like the other payload-free reads (get_state, get_tool_program_branch),
        // the variant is a unit: a bare envelope with no id is also valid.
        let bare: Request = serde_json::from_value(json!({"type": "get_context_files"})).unwrap();
        assert!(matches!(bare.command, Command::GetContextFiles));
        assert_eq!(bare.id, None);
        // The read is listed among supported commands but is never an event.
        assert!(!SUPPORTED_EVENTS.contains(&"get_context_files"));
    }

    #[test]
    fn child_inspection_capability_is_exact_v1_and_advertises_only_read_commands() {
        let ready = ready(crate::args::RpcMessageUpdates::default());
        let capability = &ready["toolProgramChildren"];
        assert_eq!(
            capability,
            &json!({
                "version": 1,
                "summaryCommand": "get_tool_program_children",
                "phaseCommand": "get_tool_program_child_phases",
                "bodyCommand": "get_tool_program_child_body",
                "maxCount": 32,
                "maxPhaseCandidates": 128,
                "maxResponseBytes": 131072,
                "responseBytesScope": "pageBytes",
                "maxBodyDecodedBytes": 65536,
                "summaryState": "unknown",
                "recovery": "readOnly"
            })
        );
        for (key, matches) in [
            ("summaryCommand", 0),
            ("phaseCommand", 1),
            ("bodyCommand", 2),
        ] {
            let name = capability[key].as_str().unwrap();
            assert!(SUPPORTED_COMMANDS.contains(&name));
            let request: Request =
                serde_json::from_value(json!({"type": name, "id": "req"})).unwrap();
            assert_eq!(request.id, Some(json!("req")));
            assert!(match (matches, request.command) {
                (0, Command::GetToolProgramChildren)
                | (1, Command::GetToolProgramChildPhases)
                | (2, Command::GetToolProgramChildBody) => true,
                _ => false,
            });
        }
        for name in ["get_tool_program_children_v2", "replay_tool_program_child"] {
            assert!(!SUPPORTED_COMMANDS.contains(&name));
            assert!(serde_json::from_value::<Request>(json!({"type": name})).is_err());
        }
        assert!(capability.get("events").is_none());
        let events = &ready["toolProgramChildEvents"];
        assert_eq!(
            events,
            &json!({
                "version": 1,
                "beginEvent": "tool_program_child_begin",
                "phaseEvent": "tool_program_child_phase",
                "resyncEvent": "tool_program_child_resync_required",
                "sequence": "nativeEntrySeq-v1",
                "delivery": "bestEffortResync",
                "maxEventBytes": 32 * 1024
            })
        );
        for event in [
            "tool_program_child_begin",
            "tool_program_child_phase",
            "tool_program_child_resync_required",
        ] {
            assert!(ready["supportedEvents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|advertised| advertised == event));
        }
        assert_eq!(ready["limits"]["frameBytes"], MAX_FRAME_BYTES);
    }

    #[test]
    fn child_page_budget_does_not_claim_to_bound_the_compatibility_response_frame() {
        let data = json!({"body": "x".repeat(100_000)});
        assert!(serde_json::to_vec(&data).unwrap().len() <= 131072);
        let frame = response(
            Some(json!("req")),
            "get_tool_program_child_body",
            Ok(Some(data)),
        );
        let bytes = serde_json::to_vec(&frame).unwrap().len();
        assert!(bytes > 131072);
        assert!(bytes < MAX_FRAME_BYTES);
        assert_eq!(frame["data"], frame["result"]);
    }

    #[test]
    fn extension_commands_are_advertised_and_args_default_to_empty() {
        for name in ["get_commands", "execute_command"] {
            assert!(SUPPORTED_COMMANDS.contains(&name));
        }
        let request: Request = serde_json::from_value(json!({
            "type": "execute_command", "command": "/example"
        }))
        .unwrap();
        assert!(
            matches!(request.command, Command::ExecuteExtension { command, args }
            if command == "/example" && args.is_empty())
        );
        assert!(serde_json::from_value::<Request>(json!({
            "type": "execute_command", "command": "example", "args": 42
        }))
        .is_err());
    }

    #[test]
    fn ready_advertises_the_p0_contract() {
        for mode in [
            crate::args::RpcMessageUpdates::CompactDeltas,
            crate::args::RpcMessageUpdates::Snapshot,
        ] {
            assert_eq!(ready(mode)["semantics"]["messageUpdates"], mode.as_str());
        }
        let value = ready(crate::args::RpcMessageUpdates::default());
        assert_eq!(value["protocol"], "rpi");
        assert_eq!(value["semantics"]["messageIds"], "sessionEntryId-v1");
        assert_eq!(value["semantics"]["settlementEvent"], "agent_settled");
        assert!(value["supportedCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command == "prompt"));
    }

    #[test]
    fn ready_advertises_the_read_only_history_snapshot() {
        let value = ready(crate::args::RpcMessageUpdates::default());
        assert!(value["supportedCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command == "get_messages"));
    }

    #[test]
    fn ready_advertises_resuming_an_interrupted_run() {
        let value = ready(crate::args::RpcMessageUpdates::default());
        assert!(value["supportedCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command == "resume_pending"));
    }

    #[test]
    fn ready_advertises_compaction() {
        let value = ready(crate::args::RpcMessageUpdates::default());
        assert!(value["supportedCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command == "compact"));
    }

    #[test]
    fn compaction_settings_commands_have_expected_shapes() {
        let request: Request = serde_json::from_value(json!({
            "type": "set_compaction_settings", "id": 7,
            "enabled": true, "reserveTokens": 24000, "keepRecentTokens": 12000
        }))
        .unwrap();
        assert!(matches!(
            request.command,
            Command::SetCompactionSettings {
                enabled: true,
                reserve_tokens: Some(24000),
                keep_recent_tokens: Some(12000)
            }
        ));
        let request: Request =
            serde_json::from_value(json!({"type": "get_compaction_settings", "id": 8})).unwrap();
        assert!(matches!(request.command, Command::GetCompactionSettings));
        assert!(SUPPORTED_COMMANDS.contains(&"get_compaction_settings"));
        assert!(SUPPORTED_COMMANDS.contains(&"set_compaction_settings"));
        let ready = ready(crate::args::RpcMessageUpdates::default());
        assert_eq!(
            ready["compactionSettings"]["command"],
            "set_compaction_settings"
        );
        assert_eq!(
            ready["compactionSettings"]["getCommand"],
            "get_compaction_settings"
        );
        assert_eq!(ready["compactionSettings"]["scope"], "base");
        assert_eq!(
            ready["compactionSettings"]["field"],
            "compaction.reserveTokens"
        );
    }

    #[test]
    fn compact_payload_carries_instructions() {
        let request: Request = serde_json::from_value(json!({
            "type": "compact", "id": 5, "customInstructions": "keep the decisions"
        }))
        .unwrap();
        assert!(matches!(
            request.command,
            Command::Compact {
                custom_instructions: Some(_)
            }
        ));
    }

    #[test]
    fn resume_pending_is_a_bare_command() {
        let request: Request =
            serde_json::from_value(json!({"type": "resume_pending", "id": 4})).unwrap();
        assert!(matches!(request.command, Command::ResumePending));
    }

    #[test]
    fn get_messages_payload_keeps_its_limit_and_cursor() {
        let request: Request = serde_json::from_value(json!({
            "type": "get_messages", "id": 3, "limit": 25, "beforeId": "entry-12",
            "includeParentIds": true
        }))
        .unwrap();
        let Command::GetMessages(query) = request.command else {
            panic!("expected a transcript request");
        };
        assert_eq!(query.limit, Some(25));
        assert_eq!(query.before_id.as_deref(), Some("entry-12"));
        assert_eq!(query.include_parent_ids, true);
    }

    #[test]
    fn auth_commands_keep_secret_fields_in_request_only() {
        let request: Request = serde_json::from_value(json!({
            "type": "set_api_key",
            "id": 8,
            "provider": "anthropic",
            "apiKey": "secret-fixture"
        }))
        .unwrap();
        assert!(matches!(
            request.command,
            Command::SetApiKey { provider, api_key }
                if provider == "anthropic" && api_key == "secret-fixture"
        ));
        let status = response(
            Some(json!(8)),
            "set_api_key",
            Ok(Some(json!({
                "provider": "anthropic",
                "ready": true,
                "source": "auth.json",
                "requiresRestart": true
            }))),
        );
        assert!(!status.to_string().contains("secret-fixture"));
    }
    #[test]
    fn provider_configuration_payloads_are_valid_rpc_commands() {
        let set: Request = serde_json::from_value(json!({
            "type": "set_provider_config",
            "provider": "gateway",
            "api": "openai-completions",
            "baseUrl": "https://api.example.test/v1",
            "apiKey": "fixture-key",
            "modelId": "model-a",
            "modelName": "Model A",
            "contextWindow": 128000,
            "maxOutputTokens": 4096,
            "supportsImages": true
        }))
        .unwrap();
        assert!(matches!(
            set.command,
            Command::SetProviderConfig {
                provider,
                model_id,
                supports_images: Some(true),
                ..
            } if provider == "gateway" && model_id == "model-a"
        ));

        let update: Request = serde_json::from_value(json!({
            "type": "update_provider_config",
            "provider": "gateway",
            "api": "openai-completions",
            "baseUrl": "https://api.example.test/v1",
            "apiKey": "",
            "modelId": "model-b"
        }))
        .unwrap();
        assert!(matches!(
            update.command,
            Command::UpdateProviderConfig {
                provider,
                api_key: Some(key),
                model_id,
                ..
            } if provider == "gateway" && key.is_empty() && model_id == "model-b"
        ));

        for kind in ["get_provider_models", "test_provider_config"] {
            let request: Request = serde_json::from_value(json!({
                "type": kind,
                "api": "openai-completions",
                "baseUrl": "https://api.example.test/v1",
                "apiKey": "fixture-key"
            }))
            .unwrap();
            match (kind, request.command) {
                ("get_provider_models", Command::GetProviderModels { .. })
                | ("test_provider_config", Command::TestProviderConfig { .. }) => {}
                _ => panic!("unexpected command for {kind}"),
            }
        }

        let delete: Request = serde_json::from_value(json!({
            "type": "delete_provider_config",
            "provider": "gateway"
        }))
        .unwrap();
        assert!(matches!(
            delete.command,
            Command::DeleteProviderConfig { provider } if provider == "gateway"
        ));
    }

    #[test]
    fn prompt_payload_accepts_legacy_content_and_prompt_fields() {
        for field in ["content", "prompt"] {
            let request: Request = serde_json::from_value(json!({
                "type": "prompt",
                field: "legacy text"
            }))
            .unwrap();
            assert!(
                matches!(request.command, Command::Prompt { content: PromptPayload::Legacy(message), .. } if message == "legacy text")
            );
        }
    }

    #[test]
    fn oauth_payload_keeps_provider_action_and_input() {
        let request: Request = serde_json::from_value(json!({
            "type": "oauth",
            "id": 9,
            "provider": "example",
            "action": "begin",
            "input": {"code": "fixture"}
        }))
        .unwrap();
        assert!(matches!(
            request.command,
            Command::OAuth { provider, action, input: Some(input) }
                if provider == "example"
                    && action == "begin"
                    && input["code"] == "fixture"
        ));
    }

    #[test]
    fn response_has_canonical_success_data_shape() {
        let value = response(
            Some(json!(7)),
            "prompt",
            Ok(Some(json!({"accepted": true}))),
        );
        assert_eq!(value["type"], "response");
        assert_eq!(value["success"], true);
        assert_eq!(value["status"], "ok");
        assert_eq!(value["data"]["accepted"], true);
        assert_eq!(value["result"]["accepted"], true);
        let legacy: crate::remote::protocol::RemoteResponse =
            serde_json::from_value(value).unwrap();
        assert!(legacy.is_ok());
        assert_eq!(legacy.result.unwrap()["accepted"], true);
    }
}
