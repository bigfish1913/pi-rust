//! Native session RPC over an authenticated Host area connection.

use super::{
    client::{encode_frame, read_frame, write_frame, Failure},
    ordinary::{AreaPeer, BackendReport, OrdinaryClient, OrdinaryOutput},
    protocol::{Hello, HostId, RequestId, MAX_FRAME_BYTES, MAX_SUBMIT_PROMPT_BYTES},
    service::{attach_area_peer, HostService, ServiceError},
    AgentId, AgentState,
};
use crate::remote::protocol::{RemoteCommand, RemoteEvent};
use rpi_agent::{AgentEmitter, AgentEvent};
use rpi_extensions::UiDialogMailbox;
use rpi_harness::agent_harness::HarnessRunOutcome;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as SyncMutex, Weak},
    time::Duration,
};
use tokio::{
    io::AsyncWrite,
    net::UnixStream,
    sync::{broadcast, Mutex},
};
use tokio_util::sync::CancellationToken;

const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const DIALOG_POLL_INTERVAL: Duration = Duration::from_millis(20);
pub(super) const RESPONSE_TOO_LARGE: &str =
    "Host response exceeds frame budget; request a smaller page";
const COMMANDS: &[&str] = &[
    "get_state",
    "get_changelog",
    "set_session_name",
    "get_branch_overview",
    "get_context_files",
    "get_context_inventory",
    "get_messages",
    "get_display_history",
    "get_message_summaries",
    "get_message_window",
    "get_history",
    "get_session_tree",
    "start_session_export",
    "read_session_export",
    "release_session_export",
    "navigate",
    "get_available_models",
    "set_model",
    "get_available_thinking_levels",
    "set_thinking_level",
    "get_commands",
    "get_available_skills",
    "execute_command",
    "prompt",
    "abort",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionHello {
    pub session_rpc: Hello,
    pub agent_id: AgentId,
}

/// Ephemeral delivery from the owning Harness. Slow readers reconnect and
/// fetch a fresh bounded transcript. No observer can slow an Agent down.
#[derive(Clone)]
pub(in crate::host) struct Events(broadcast::Sender<Arc<[u8]>>);

impl Events {
    pub(super) fn new() -> Self {
        Self(broadcast::channel(128).0)
    }

    fn send(&self, value: Value) {
        if let Ok(bytes) = encode_frame(&value, MAX_FRAME_BYTES) {
            let _ = self.0.send(bytes.into());
        } else {
            let _ = self.0.send(Arc::from(&b"{\"type\":\"host_error\",\"error\":\"Host event exceeded the frame budget\"}"[..]));
        }
    }

    pub(in crate::host) fn admitted(&self, messages: &[rpi_agent::AgentMessage], entry_id: &str) {
        if self.0.receiver_count() == 0 {
            return;
        }
        for (index, message) in messages.iter().enumerate() {
            let id = if index == 0 {
                entry_id.to_owned()
            } else {
                format!("{entry_id}-{index}")
            };
            self.send(json!({"type":"message_end", "messageId":id, "message":message}));
        }
    }

    pub(in crate::host) fn thinking_changed(&self, level: &Value) {
        self.send(json!({"type":"thinking_level_changed", "thinkingLevel":level}));
    }

    pub(in crate::host) fn session_name_changed(&self, name: &serde_json::Value) {
        self.send(json!({"type":"session_name_changed", "sessionName":name}));
    }

    pub(in crate::host) fn session_tree_changed(&self) {
        self.send(json!({"type":"session_tree_changed"}));
    }

    pub(in crate::host) fn model_changed(&self, model: &rpi_ai::Model) {
        self.send(json!({"type":"model_changed", "modelId":model.id, "provider":model.provider}));
    }

    pub(in crate::host) fn settled(&self, report: &BackendReport, pending_resume: bool) {
        if self.0.receiver_count() == 0 {
            return;
        }
        let (outcome, error) = if report.persistence_uncertain || report.catalog_error.is_some() {
            ("failed", Some("Host could not confirm run settlement"))
        } else {
            match &report.outcome {
                Ok(OrdinaryOutput::Run(result)) => match &result.outcome {
                    HarnessRunOutcome::Completed { .. } => ("completed", None),
                    HarnessRunOutcome::Aborted { .. } => ("aborted", None),
                    HarnessRunOutcome::Failed { .. } => ("failed", Some("Host run failed")),
                    HarnessRunOutcome::Suspended { .. } => {
                        ("failed", Some("Host run is suspended"))
                    }
                },
                Ok(_) => ("completed", None),
                Err(_) => ("failed", Some("Host run failed")),
            }
        };
        self.send(json!({"type":"agent_settled", "outcome":outcome,
            "aborted":outcome == "aborted", "error":error,"pendingResume":pending_resume}));
    }
}

impl AgentEmitter for Events {
    fn emit(&self, event: AgentEvent) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.try_emit(event);
        Box::pin(async {})
    }

    fn try_emit(&self, event: AgentEvent) {
        if self.0.receiver_count() != 0 {
            let projected = crate::remote::protocol::RemoteEvent::from_agent_event(&event);
            if let Ok(value) = serde_json::to_value(projected) {
                self.send(value);
            }
        }
    }
}

pub(in crate::host) struct Dialogs {
    mailbox: UiDialogMailbox,
    peer: SyncMutex<Weak<DialogPeer>>,
}

impl Dialogs {
    pub(in crate::host) fn new(mailbox: UiDialogMailbox) -> Self {
        Self {
            mailbox,
            peer: SyncMutex::new(Weak::new()),
        }
    }

    pub(in crate::host) fn attach(&self) -> super::ordinary::BackendResult<Arc<DialogPeer>> {
        let mut peer = self.peer.lock().unwrap();
        if let Some(peer) = peer.upgrade() {
            return Ok(peer);
        }
        let generation = self.mailbox.try_attach_with_generation().ok_or(
            super::ordinary::BackendError::Binding("Host area dialog mailbox is unavailable"),
        )?;
        let attachment = Arc::new(DialogPeer {
            mailbox: self.mailbox.clone(),
            generation,
            active: SyncMutex::new(BTreeMap::new()),
        });
        *peer = Arc::downgrade(&attachment);
        Ok(attachment)
    }
}

/// The authenticated peers share one attachment for the lifetime of the last peer.
pub(in crate::host) struct DialogPeer {
    mailbox: UiDialogMailbox,
    generation: u64,
    active: SyncMutex<BTreeMap<String, Arc<[u8]>>>,
}

impl Drop for DialogPeer {
    fn drop(&mut self) {
        self.mailbox.detach_if_generation(self.generation);
    }
}

impl DialogPeer {
    fn refresh(&self, seen: &mut BTreeSet<String>, events: &Events) -> Vec<Arc<[u8]>> {
        let mut active = self.active.lock().unwrap();
        active.retain(|id, _| self.mailbox.is_pending(id));
        for request in self.mailbox.take_all_unreserved() {
            let event = RemoteEvent::UiDialogRequest {
                request_id: request.request_id.clone(),
                tool_call_id: request.tool_call_id,
                ui: request.ui,
            };
            match encode_frame(&event, MAX_FRAME_BYTES) {
                Ok(frame) => {
                    active.insert(request.request_id, frame.into());
                }
                Err(_) => {
                    let _ = self.mailbox.cancel(&request.request_id);
                    events.send(json!({"type":"host_error","error":"Host dialog exceeded the frame budget"}));
                }
            }
        }
        for notice in self.mailbox.take_notifications() {
            let event = RemoteEvent::ExtensionUiRequest {
                id: uuid::Uuid::new_v4().to_string(),
                method: "notify".into(),
                message: notice.message,
                notify_type: notice.notify_type,
            };
            events.send(serde_json::to_value(event).expect("UI notification serializes"));
        }
        let mut frames = Vec::new();
        seen.retain(|id| {
            if active.contains_key(id) {
                return true;
            }
            let event = RemoteEvent::UiDialogClosed {
                request_id: id.clone(),
            };
            // The matching request already fit in one frame.
            frames.push(
                encode_frame(&event, MAX_FRAME_BYTES)
                    .expect("UI closure fits")
                    .into(),
            );
            false
        });
        for (id, frame) in active.iter() {
            if seen.insert(id.clone()) {
                frames.push(frame.clone());
            }
        }
        frames
    }

    fn respond(&self, msg: &Value) -> Result<Value, String> {
        let RemoteCommand::UiDialogResponse {
            request_id,
            answer,
            cancelled,
        } = serde_json::from_value(msg.clone()).map_err(|_| "invalid UI dialog response")?
        else {
            return Err("invalid UI dialog response".into());
        };
        // Only presented requests can be resolved here. Share the lock with
        // refresh and other responders so the first answer or cancellation wins.
        let mut active = self.active.lock().unwrap();
        if !active.contains_key(&request_id) || !self.mailbox.is_pending(&request_id) {
            return Err("UI request is no longer pending".into());
        }
        if cancelled {
            self.mailbox.cancel(&request_id)?;
        } else {
            self.mailbox
                .respond(&request_id, answer.unwrap_or(Value::Null))?;
        }
        active.remove(&request_id);
        Ok(json!({"accepted": true, "requestId":request_id}))
    }
}

#[derive(Default)]
pub(super) struct SessionRoutes {
    pub agents: BTreeSet<AgentId>,
    pub restore_on_attach: bool,
}

pub(super) struct Session {
    agent_id: AgentId,
    host_id: HostId,
    client: OrdinaryClient,
    events: Events,
    peer: AreaPeer,
}

impl Session {
    pub(super) async fn open(
        service: &HostService,
        agent_id: AgentId,
        host_id: HostId,
        restore: Option<(Arc<Mutex<()>>, super::daemon::DaemonAdministration)>,
    ) -> Result<Self, ServiceError> {
        let (client, (events, peer)) = if let Some((gate, administration)) = restore {
            let gate = gate.lock_owned().await;
            let service = service.clone();
            service
                .clone()
                .with_administration(move |reserved| {
                    Box::pin(async move {
                        // The owned transaction keeps serialization after a lost waiter.
                        let _gate = gate;
                        match service.ordinary_client(agent_id) {
                            Ok(client) => {
                                let attachment = attach_area_peer(&client).await?;
                                Ok((client, attachment))
                            }
                            Err(ServiceError::NotLoaded) => {
                                let record = reserved
                                    .catalog()
                                    .get(agent_id)
                                    .await
                                    .map_err(super::ordinary::BackendError::from)?;
                                if record.state != AgentState::Unloaded {
                                    return Err(ServiceError::NotLoaded);
                                }
                                let prepared = administration.prepare_attach(agent_id).await?;
                                if record.spec != prepared.spec {
                                    return Err(ServiceError::NotLoaded);
                                }
                                reserved
                                    .restore_for_attach(prepared, reserved.catalog().guard(&record))
                                    .await
                            }
                            Err(error) => Err(error),
                        }
                    })
                })
                .await?
        } else {
            let client = service.ordinary_client(agent_id)?;
            let attachment = attach_area_peer(&client).await?;
            (client, attachment)
        };
        Ok(Self {
            agent_id,
            host_id,
            client,
            events,
            peer,
        })
    }

    pub(super) async fn serve(&self, stream: UnixStream, stop: CancellationToken) {
        let _ = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(()),
            _ = self.peer.closed.cancelled() => Ok(()),
            result = self.exchange(stream) => result,
        };
    }

    async fn exchange(&self, stream: UnixStream) -> Result<(), Failure> {
        let mut events = self.events.0.subscribe();
        let (mut read, mut write) = stream.into_split();
        let state = tokio::time::timeout(
            COMMAND_TIMEOUT,
            self.client.area_command("get_state", &Value::Null),
        )
        .await
        .map_err(|_| Failure::Timeout)?
        .map_err(|_| Failure::Closed)?;
        let mut commands = COMMANDS.to_vec();
        if self.peer.dialogs.is_some() {
            commands.push("ui_dialog_response");
        }
        let ready = json!({"type":"ready","protocol":"rpi","version":1,
            "hostId":self.host_id,"agentId":self.agent_id,"sessionId":state["sessionId"],
            "state":state,"supportedCommands":commands,"clientSurfaceVersion":1,"clientVersion":true});
        send(&mut write, &ready).await?;
        if state["activeOperation"].is_object() {
            send(&mut write, &json!({"type":"agent_start"})).await?;
        }
        let mut seen_dialogs = BTreeSet::new();
        let mut exports = crate::rpc::session_export::Exports::default();
        let mut dialog_poll = tokio::time::interval(DIALOG_POLL_INTERVAL);
        dialog_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let request = read_frame::<_, Value>(&mut read, MAX_FRAME_BYTES);
            tokio::pin!(request);
            let command = loop {
                tokio::select! {
                    request = &mut request => break request?,
                    event = events.recv() => {
                        let event = event.map_err(|_| Failure::Closed)?;
                        timed_write(&mut write, &event).await?;
                    }
                    _ = dialog_poll.tick(), if self.peer.dialogs.is_some() => {
                        if let Some(dialogs) = &self.peer.dialogs {
                            for frame in dialogs.refresh(&mut seen_dialogs, &self.events) {
                                timed_write(&mut write, &frame).await?;
                            }
                        }
                    }
                }
            };
            let kind = command["type"].as_str().unwrap_or_default();
            let result = tokio::time::timeout(COMMAND_TIMEOUT, async {
                match kind {
                    "get_changelog" => crate::changelog::rpc_page(&command),
                    "start_session_export" => self
                        .client
                        .prepare_export(&command)
                        .await
                        .map(|export| exports.start(export)),
                    "read_session_export" => exports.read(&command),
                    "release_session_export" => exports.release(&command),
                    _ => self.command(kind, &command).await,
                }
            })
            .await
            .unwrap_or_else(|_| {
                Err("Host command timed out; inspect the Session before retrying".into())
            });
            let id = &command["id"];
            let mut response = match result {
                Ok(data) => {
                    json!({"type":"response","id":id,"command":kind,"success":true,"data":data})
                }
                Err(error) => {
                    json!({"type":"response","id":id,"command":kind,"success":false,"error":error})
                }
            };
            if kind == "get_messages" && command["terminalHistory"] == true {
                fit_terminal_history(&mut response)?;
            }
            match send(&mut write, &response).await {
                Err(Failure::FrameTooLarge) => {
                    let mut error = json!({
                        "type":"response","id":id,"command":kind,"success":false,"error":RESPONSE_TOO_LARGE
                    });
                    let page = &response["data"];
                    if kind == "get_messages"
                        && page["firstId"].is_string()
                        && page["firstId"] == page["lastId"]
                    {
                        // A singleton cannot be reduced further. Its ID is
                        // the exclusive cursor for the next older page.
                        error["beforeId"] = page["firstId"].clone();
                    }
                    let sent = send(&mut write, &error).await;
                    if sent == Err(Failure::FrameTooLarge)
                        && error.as_object_mut().unwrap().remove("beforeId").is_some()
                    {
                        send(&mut write, &error).await?;
                    } else {
                        sent?;
                    }
                }
                result => result?,
            }
        }
    }

    async fn command(&self, kind: &str, msg: &Value) -> Result<Value, String> {
        match kind {
            "prompt" => {
                use crate::rpc::prompt_content::ParsedPrompt;
                let prompt = if msg.get("contentBlocks").is_some() {
                    let request = msg.clone();
                    let parsed = tokio::task::spawn_blocking(move || {
                        crate::rpc::prompt_content::parse_prompt_content(&request)
                    })
                    .await
                    .map_err(|_| "Host prompt validation failed")??;
                    match parsed {
                        ParsedPrompt::Blocks(blocks) => {
                            if blocks
                                .iter()
                                .any(|block| matches!(block, rpi_ai::Content::Image(_)))
                            {
                                let state =
                                    self.client.area_command("get_state", &Value::Null).await?;
                                let catalog = self
                                    .client
                                    .area_command("get_available_models", &Value::Null)
                                    .await?;
                                let accepts_images =
                                    catalog["models"].as_array().into_iter().flatten().any(
                                        |model| {
                                            model["id"] == state["modelId"]
                                                && model["provider"] == state["provider"]
                                                && model["input"].as_array().is_some_and(|input| {
                                                    input.iter().any(|item| item == "image")
                                                })
                                        },
                                    );
                                if !accepts_images {
                                    return Err(
                                        "selected Host model does not support image input".into()
                                    );
                                }
                            }
                            rpi_ai::types::UserContent::Blocks(blocks)
                        }
                        ParsedPrompt::Legacy(_) => return Err("invalid Host prompt blocks".into()),
                    }
                } else {
                    let text = msg["message"]
                        .as_str()
                        .filter(|text| {
                            !text.trim().is_empty() && text.len() <= MAX_SUBMIT_PROMPT_BYTES
                        })
                        .ok_or("Host area prompt requires bounded text")?;
                    if msg.get("images").is_some_and(|value| value != &json!([])) {
                        return Err("use ordered contentBlocks for image input".into());
                    }
                    rpi_ai::types::UserContent::Text(text.to_owned())
                };
                let mut message = rpi_ai::UserMessage::new(prompt, crate::modes::rpc_now_ms());
                crate::rpc::prompt_content::ClientTurn::parse(msg)?.apply(&mut message);
                let ticket = self
                    .client
                    .submit_admitted(
                        self.host_id.to_string(),
                        RequestId::new().to_string(),
                        vec![message.into()],
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let receipt = ticket.wait_admitted().await.map_err(|e| e.to_string())?;
                Ok(json!({"accepted": true, "requestId":receipt.request_id}))
            }
            "abort" => {
                let snapshot = self.client.snapshot().await.map_err(|e| e.to_string())?;
                let aborted = match snapshot.ticket {
                    Some(ticket) => self
                        .client
                        .cancel(ticket)
                        .await
                        .map_err(|e| e.to_string())?,
                    None => false,
                };
                Ok(json!({"aborted":aborted}))
            }
            "ui_dialog_response" => self
                .peer
                .dialogs
                .as_ref()
                .ok_or("command is unavailable for this Host area")?
                .respond(msg),
            _ => self.client.area_command(kind, msg).await,
        }
    }
}

pub(super) fn display_history_budget(request: &Value) -> Result<usize, String> {
    let response = json!({
        "type": "response", "id": request["id"], "command": "get_display_history",
        "success": true, "data": null,
    });
    let envelope =
        encode_frame(&response, MAX_FRAME_BYTES).map_err(|_| RESPONSE_TOO_LARGE.to_owned())?;
    Ok(MAX_FRAME_BYTES - envelope.len() + b"null".len())
}

fn fit_terminal_history(response: &mut Value) -> Result<(), Failure> {
    let Some(messages) = response
        .get_mut("data")
        .and_then(|data| data.get_mut("messages"))
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
    else {
        return Ok(());
    };
    let older_cursor = if response["data"]["hasMore"] == true {
        response["data"]["firstId"].as_str().map(str::to_owned)
    } else {
        None
    };
    response["data"] = json!({"messages": [], "skippedOversized": false});
    let frame_len = encode_frame(response, MAX_FRAME_BYTES)?.len();
    // Encoding the empty array accounts for the envelope and the brackets.
    // Each additional row also needs a comma after the first row.
    let capacity = MAX_FRAME_BYTES - frame_len;
    let mut available = capacity;
    let mut selected = Vec::new();
    let mut skipped_oversized = false;
    for message in messages.into_iter().rev() {
        if !matches!(message["role"].as_str(), Some("user" | "assistant")) {
            continue;
        }
        let size = match encode_frame(&message, capacity) {
            Ok(bytes) => bytes.len() + usize::from(!selected.is_empty()),
            Err(Failure::FrameTooLarge) => {
                skipped_oversized = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        if size > available {
            break;
        }
        available -= size;
        selected.push(message);
    }
    let next_before = older_cursor.filter(|_| selected.is_empty());
    selected.reverse();
    response["data"] = json!({"messages": selected, "skippedOversized": skipped_oversized});
    if let Some(before) = next_before {
        response["data"]["nextBeforeId"] = json!(before);
        if encode_frame(response, MAX_FRAME_BYTES).is_err() {
            response["data"]
                .as_object_mut()
                .unwrap()
                .remove("nextBeforeId");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attached_peers_share_dialog_delivery_and_only_one_answer_wins() {
        let mailbox = UiDialogMailbox::new();
        let dialogs = Dialogs::new(mailbox.clone());
        let a = dialogs.attach().unwrap();
        let b = dialogs.attach().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        mailbox
            .handle(json!({"op":"open","requestId":"ask","ui":{"kind":"input"}}))
            .unwrap();
        let events = Events::new();
        let mut seen_a = BTreeSet::new();
        let mut seen_b = BTreeSet::new();
        assert_eq!(a.refresh(&mut seen_a, &events).len(), 1);
        assert_eq!(b.refresh(&mut seen_b, &events).len(), 1);
        assert!(a.refresh(&mut seen_a, &events).is_empty());
        a.respond(
            &json!({"type":"ui_dialog_response","requestId":"ask","answer":{"values":["yes"]}}),
        )
        .unwrap();
        assert!(b
            .respond(&json!({"type":"ui_dialog_response","requestId":"ask","cancelled":true}))
            .is_err());
        assert_eq!(b.refresh(&mut seen_b, &events).len(), 1);
        drop(a);
        assert!(mailbox.is_attached());
        drop(b);
        assert!(!mailbox.is_attached());
    }

    #[test]
    fn terminal_history_keeps_the_newest_renderable_rows_in_one_frame() {
        let mut response = json!({
            "type":"response","success":true,"command":"get_messages","id":"history",
            "data":{"messages":[
                {"role":"user", "entryId":"older", "content":"o".repeat(MAX_FRAME_BYTES / 2)},
                {"role":"toolResult", "entryId":"hidden", "content":"h".repeat(MAX_FRAME_BYTES)},
                {"role":"assistant", "entryId":"oversized", "content":"x".repeat(MAX_FRAME_BYTES)},
                {"role":"user", "entryId":"recent", "content":"r".repeat(MAX_FRAME_BYTES / 2)},
                {"role":"assistant", "entryId":"latest", "content":"latest"},
            ]}
        });
        fit_terminal_history(&mut response).unwrap();
        let ids: Vec<_> = response["data"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["entryId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["recent", "latest"]);
        assert_eq!(response["data"]["skippedOversized"], true);
        assert!(encode_frame(&response, MAX_FRAME_BYTES).is_ok());
    }

    #[test]
    fn terminal_history_can_continue_before_a_full_page_of_oversized_rows() {
        let mut response = json!({
            "type":"response","success":true,"command":"get_messages","id":"history",
            "data":{"firstId":"older", "hasMore":true, "messages":[
                {"role":"user", "entryId":"older", "content":"o".repeat(MAX_FRAME_BYTES)},
                {"role":"assistant", "entryId":"newer", "content":"x".repeat(MAX_FRAME_BYTES)},
            ]}
        });
        fit_terminal_history(&mut response).unwrap();
        assert_eq!(response["data"]["messages"], json!([]));
        assert_eq!(response["data"]["skippedOversized"], true);
        assert_eq!(response["data"]["nextBeforeId"], "older");
        assert!(encode_frame(&response, MAX_FRAME_BYTES).is_ok());
    }
}

async fn timed_write(writer: &mut (impl AsyncWrite + Unpin), frame: &[u8]) -> Result<(), Failure> {
    tokio::time::timeout(WRITE_TIMEOUT, write_frame(writer, frame))
        .await
        .map_err(|_| Failure::Timeout)?
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<(), Failure> {
    timed_write(writer, &encode_frame(value, MAX_FRAME_BYTES)?).await
}

#[cfg(target_os = "macos")]
pub(super) fn io_error(error: Failure) -> std::io::Error {
    std::io::Error::other(format!("Host session connection failed: {error:?}"))
}
