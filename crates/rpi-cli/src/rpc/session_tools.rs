//! RPC-only direct calls. The caller must already own this session transport.
//! A call is scoped to one tool snapshot and does not start a provider turn.
use super::{
    protocol::response,
    writer::{write_line, RpcWriter},
};
use rpi_ai::types::{Content, Tool};
use rpi_harness::agent_harness::AgentHarness;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, OnceLock},
};
use tokio_util::sync::CancellationToken;

pub(crate) const COMMANDS: [&str; 4] = [
    "list_session_tools",
    "call_session_tool",
    "cancel_session_tool",
    "get_session_tool_call",
];

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Request {
    #[serde(rename = "list_session_tools")]
    List { names: Vec<String> },
    #[serde(rename = "call_session_tool")]
    Call {
        call_id: String,
        name: String,
        schema_id: String,
        arguments: Value,
    },
    #[serde(rename = "cancel_session_tool")]
    Cancel { call_id: String },
    #[serde(rename = "get_session_tool_call")]
    Status { call_id: String },
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn schema_id(tool: &Tool) -> Result<String, String> {
    let bytes = serde_json::to_vec(tool).map_err(|_| "invalid tool schema")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

// The connection owns this ledger. Keep short-lived output separate from
// consumed IDs so dropping an old result cannot re-enable a write.
const MAX_IDS: usize = 4096;
const MAX_RESULTS: usize = 32;
#[derive(Default)]
pub(crate) struct Calls {
    active: Option<(String, CancellationToken)>,
    used: HashSet<uuid::Uuid>,
    results: VecDeque<(String, Arc<OnceLock<Value>>)>,
}

impl Drop for Calls {
    fn drop(&mut self) {
        if let Some((_, cancel)) = &self.active {
            cancel.cancel();
        }
    }
}

impl Calls {
    pub(crate) fn dispatch(
        &mut self,
        harness: &AgentHarness,
        mut msg: Value,
        out: &RpcWriter,
        busy: bool,
    ) -> Result<Job, String> {
        let id = msg
            .as_object_mut()
            .and_then(|f| f.remove("id"))
            .ok_or("missing request id")?;
        let request: Request =
            serde_json::from_value(msg).map_err(|_| "invalid session tool request")?;
        match request {
            Request::List { names } => {
                if names.is_empty()
                    || names.len() > 32
                    || !names.iter().all(|name| valid_name(name))
                {
                    return Err("invalid tool names".into());
                }
                let mut list = Vec::new();
                let mut size = 0;
                let mut truncated = false;
                for tool in harness.session_tools(&names).map_err(|e| e.to_string())? {
                    let item = json!({"name":tool.name,"schemaId":schema_id(&tool)?,"parameters":tool.parameters,"description":tool.description});
                    let bytes = item.to_string().len() + 1;
                    if size + bytes > 56 * 1024 {
                        truncated = true;
                        continue;
                    }
                    list.push(item);
                    size += bytes;
                }
                Ok(Job::Immediate(json!({"tools":list,"truncated":truncated})))
            }
            Request::Status { call_id } => {
                let Some((_, result)) = self.results.iter().find(|(key, _)| key == &call_id) else {
                    return Ok(Job::Immediate(json!({"state":"notFound"})));
                };
                let value = match result.get() {
                    Some(result) => json!({"state":"settled","result":result}),
                    None if Arc::strong_count(result) > 1 => json!({"state":"pending"}),
                    None => json!({"state":"unknown"}),
                };
                Ok(Job::Immediate(value))
            }
            Request::Cancel { call_id } => {
                let mut requested = false;
                if let Some((current, cancel)) = &self.active {
                    if *current == call_id && !cancel.is_cancelled() {
                        cancel.cancel();
                        requested = true;
                    }
                }
                Ok(Job::Immediate(json!({"requested":requested})))
            }
            Request::Call {
                call_id,
                name,
                schema_id: expected,
                arguments,
            } => {
                if busy
                    || self
                        .active
                        .as_ref()
                        .is_some_and(|(_, signal)| !signal.is_cancelled())
                {
                    return Err("session busy".into());
                }
                let uuid = uuid::Uuid::parse_str(&call_id).map_err(|_| "invalid callId")?;
                if self.used.contains(&uuid) {
                    return Err("callId already used, query get_session_tool_call".into());
                }
                if self.used.len() >= MAX_IDS {
                    return Err("tool call ID limit reached".into());
                }
                if !valid_name(&name)
                    || !arguments.is_object()
                    || arguments.to_string().len() > 16 * 1024
                {
                    return Err("invalid session tool arguments".into());
                }
                let mut tools = harness
                    .session_tools(std::slice::from_ref(&name))
                    .map_err(|e| e.to_string())?;
                if tools.len() != 1 || schema_id(&tools[0])? != expected {
                    return Err("tool unavailable or changed".into());
                }
                let tool = tools.remove(0);
                let Content::ToolCall(call) = Content::tool_call(&call_id, name, arguments) else {
                    unreachable!()
                };
                let cancel = CancellationToken::new();
                let receipt = Arc::new(OnceLock::new());
                self.used.insert(uuid);
                if self.results.len() == MAX_RESULTS {
                    self.results.pop_front();
                }
                self.results.push_back((call_id.clone(), receipt.clone()));
                self.active = Some((call_id.clone(), cancel.clone()));
                let signal = cancel.clone();
                let done = signal.clone().drop_guard();
                let owner = harness.clone();
                let output = out.clone();
                let task = tokio::spawn(async move {
                    let result = owner.call_session_tool(call, &tool, signal.clone()).await;
                    let data = if signal.is_cancelled() {
                        Ok(json!({"callId":call_id,"cancelled":true}))
                    } else {
                        result
                            .map_err(|e| e.to_string())
                            .map(|(result, is_error)| render(&call_id, result, is_error))
                    };
                    if let Ok(value) = &data {
                        let _ = receipt.set(value.clone());
                    }
                    drop(receipt);
                    drop(done);
                    write_line(
                        &output,
                        &response(Some(id), "call_session_tool", data.map(Some)),
                    )
                    .await;
                });
                Ok(Job::Pending(task, cancel))
            }
        }
    }
}

pub(crate) enum Job {
    Immediate(Value),
    Pending(tokio::task::JoinHandle<()>, CancellationToken),
}

fn render(call_id: &str, result: rpi_agent::AgentToolResult, is_error: bool) -> Value {
    let mut text = String::new();
    let mut truncated = false;
    for part in result.content {
        if let rpi_agent::TextContentOrImage::Text(t) = part {
            let mut end = (8 * 1024 - text.len()).min(t.text.len());
            while !t.text.is_char_boundary(end) {
                end -= 1;
            }
            text.push_str(&t.text[..end]);
            if end < t.text.len() {
                truncated = true;
                break;
            }
        } else {
            truncated = true;
        }
    }
    json!({"callId":call_id,"isError":is_error,"text":text,"truncated":truncated})
}
