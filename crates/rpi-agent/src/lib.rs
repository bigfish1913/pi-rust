//! Mirrors `packages/agent/src` (core layer: agent + agent-loop + types + stream-fn).
//!
//! Provider-agnostic agent runtime. The LLM boundary is [`StreamSource`]: the
//! original synchronous [`StreamFn`] or a borrowed [`AsyncStreamFn`] opening an
//! [`rpi_ai::AssistantMessageEventStream`]. Everything else talks in [`AgentMessage`]
//! and never touches a provider wire format.
//!
//! M2 scope per the plan: `AgentTool` trait, `Agent` + `AgentBuilder`,
//! `run_agent_loop` / `run_agent_loop_continue` free functions, events, hooks,
//! queues, abort. The critical invariants — tool-execution ordering
//! (end in completion order, tool-result `MessageEnd` in source/ordinal order),
//! truncate-fail, and late-update suppression — live in [`agent_loop`].

#![forbid(unsafe_code)]

pub mod abort;
pub mod agent;
pub mod agent_loop;
pub mod agent_tool;
pub(crate) mod clock;
pub mod error;
pub mod events;
pub mod hooks;
mod loadout;
pub mod message;
pub mod message_end;
pub mod presentation;
pub mod queue;
pub mod stream_fn;
pub mod tool_execution_scope;
pub mod tool_program;
pub mod tool_program_observation;
mod tool_result_context;
pub mod types;

pub use abort::AbortHandle;
pub use agent::{Agent, AgentBuilder, AgentOptions};
pub use agent_loop::{
    run_agent_loop, run_agent_loop_continue, run_agent_loop_continue_with_stream,
    run_agent_loop_from_assistant, run_agent_loop_from_assistant_with_stream,
    run_agent_loop_with_stream, LoopOutcome, NewMessages,
};
pub use agent_tool::{AgentTool, LiveToolExposure, ToolLoadout, ToolNamespace, ToolReachability};
pub use error::AgentError;
pub use events::{AgentEmitter, AgentEvent, CollectorEmitter};
pub use hooks::{
    AfterToolCall, AfterToolResults, AgentLoopConfig, BeforeToolCall, ConvertToLlm, GetApiKey,
    GetFollowUpMessages, GetSteeringMessages, IncrementalConvertToLlm, PrepareNextTurn,
    ShouldStopAfterTurn, TransformContext,
};
pub use message::{AgentMessage, AgentMessageRole, CustomMessage};
pub use queue::PendingMessageQueue;
pub use stream_fn::{async_stream_fn, stream_fn, AsyncStreamFn, StreamFn, StreamSource};
pub use tool_result_context::{
    has_tool_result_context_directive, is_transient_tool_result, ToolResultContextRetention,
    EXPIRED_TOOL_RESULT_TEXT,
};
pub use types::{
    AfterToolCallContext, AfterToolCallResult, AgentContext, AgentLoopTurnUpdate, AgentState,
    AgentToolResult, BeforeToolCallContext, BeforeToolCallResult, QueueMode,
    ShouldStopAfterTurnContext, TextContentOrImage, ToolExecutionMode, ToolResultPartial,
};
