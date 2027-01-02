//! Output modes. Mirrors the v1-relevant slice of the TS
//! `packages/coding-agent/src/modes/{print-mode,json-event,rpc-mode}.ts` — the
//! three run shapes a harness-backed CLI needs:
//!
//! - [`print`] — single-shot: send the prompt(s), print the final assistant
//!   text (or the error) to stdout, exit. Mirrors TS `runPrintMode` (text mode).
//! - [`json`] — single-shot streaming: emit each harness event as a JSON line
//!   on stdout, then the final outcome. Mirrors TS `runPrintMode`
//!   (`mode === "json"`) + [`json_event::toJsonEvent`].
//! - [`interactive`] — TUI by default, or line-by-line chat with `--console`.
//!
//! All three drive the same `AgentHarness` via `AgentLane::prompt_text`.

use std::io::Write;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

use rpi_agent::events::AgentEvent;
use rpi_ai::types::{AssistantMessage, Content, ImageContent, StopReason, UserMessage};
use rpi_harness::agent_harness::{
    AgentHarness, AgentLane, CompactionOutcome, CompactionResult, HarnessRunOutcome, RunResult,
};
use rpi_harness::events::{HarnessEvent, RunEndOutcome, WatchHandle, WatchListener};
use rpi_harness::result::HarnessResult;
use rpi_harness::session::session::SessionEntryCommit;
#[cfg(test)]
use rpi_harness::session::types::EntryQuery;
use rpi_harness::session::types::{EntryOrder, LaneRecord, RecordQuery};

use tokio_util::task::AbortOnDropHandle;

use crate::args::Args;
use crate::rpc::protocol as rpc_protocol;
use crate::rpc::writer::{start_rpc_writer, write_agent_event, write_line, RpcWriter};
use crate::session_branch::{branch_entry_query, branch_snapshot};

/// Extract the concatenated text content from an assistant message. Mirrors the
/// TS print-mode loop (`for content of assistantMsg.content if type===text`).
pub fn assistant_text(msg: &AssistantMessage) -> String {
    msg.content
        .iter()
        .filter_map(|c| match c {
            Content::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect()
}

/// The exit code a run's outcome maps to. Mirrors TS print mode: error/aborted
/// ⇒ exit 1; everything else ⇒ 0.
pub fn outcome_exit_code(outcome: &HarnessRunOutcome) -> i32 {
    match outcome {
        HarnessRunOutcome::Failed { .. } | HarnessRunOutcome::Aborted { .. } => 1,
        _ => 0,
    }
}

/// Batch modes use a Tokio task so the durable run future fits on Windows
/// worker stacks even when the CLI is entered on the process main thread.
fn spawn_batch_prompt(
    lane: &Arc<dyn AgentLane>,
    prompt: String,
    images: Vec<ImageContent>,
) -> tokio::task::JoinHandle<HarnessResult<RunResult>> {
    let lane = Arc::clone(lane);
    tokio::spawn(async move { lane.prompt_text(&prompt, images).await })
}

/// `print` mode: send the initial message (prompt text + inline `@file`
/// expansions), then any follow-up messages, print the final assistant text,
/// return the exit code. Mirrors TS `runPrintMode` (text).
pub async fn print(
    harness: &AgentHarness,
    _args: &Args,
    initial: Option<String>,
    extra_messages: &[String],
    initial_images: Vec<ImageContent>,
) -> i32 {
    print_to(
        harness,
        initial,
        extra_messages,
        initial_images,
        std::io::stdout(),
    )
    .await
}

async fn print_to(
    harness: &AgentHarness,
    initial: Option<String>,
    extra_messages: &[String],
    initial_images: Vec<ImageContent>,
    mut out: impl Write,
) -> i32 {
    let lane: Arc<dyn AgentLane> = harness.lane("main");

    let mut last_exit = 0;
    let mut persistence_failed = false;
    let mut last_msg: Option<AssistantMessage> = None;

    let mut images = initial_images;
    for prompt in initial.into_iter().chain(extra_messages.iter().cloned()) {
        let outcome = match spawn_batch_prompt(&lane, prompt, std::mem::take(&mut images)).await {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!(
                    "print run task failed: {}",
                    rpi_tui::ansi::sanitize_terminal_text(&error.to_string())
                );
                return 1;
            }
        };
        // Print mode has no transcript to report into, so a write failure goes to
        // stderr. Silence here is what let a conversation stop being saved while
        // the run looked fine.
        for failure in lane.take_write_failures() {
            persistence_failed = true;
            eprintln!(
                "session not saved: could not persist {} ({})",
                rpi_tui::ansi::sanitize_terminal_text(&failure.what),
                rpi_tui::ansi::sanitize_terminal_text(&failure.message)
            );
        }
        match outcome {
            Ok(result) => {
                last_exit = outcome_exit_code(&result.outcome);
                last_msg = match result.outcome {
                    HarnessRunOutcome::Completed { final_message, .. }
                    | HarnessRunOutcome::Aborted { final_message, .. } => Some(final_message),
                    HarnessRunOutcome::Failed {
                        error,
                        final_message,
                        ..
                    } => {
                        if let Some(m) = final_message {
                            if m.stop_reason == StopReason::Error {
                                if let Some(em) = &m.error_message {
                                    eprintln!("{}", rpi_tui::ansi::sanitize_terminal_text(em));
                                }
                            }
                        }
                        if error.code == "SessionStorage" {
                            eprintln!(
                                "{}",
                                rpi_tui::ansi::sanitize_terminal_text(&session_storage_notice(
                                    &error.message
                                ))
                            );
                        } else {
                            eprintln!(
                                "run failed: {}",
                                rpi_tui::ansi::sanitize_terminal_text(&format!("{error:?}"))
                            );
                        }
                        None
                    }
                    HarnessRunOutcome::Suspended { .. } => {
                        eprintln!("run suspended (deferred) — resume is not supported in v1");
                        last_exit = 1;
                        None
                    }
                };
            }
            Err(e) => {
                eprintln!(
                    "prompt rejected: {}",
                    rpi_tui::ansi::sanitize_terminal_text(&e.to_string())
                );
                return 1;
            }
        }
    }

    // Print the final assistant text to stdout (TS: writeRawStdout text + "\n").
    if let Some(m) = &last_msg {
        match m.stop_reason {
            StopReason::Error => {
                if let Some(em) = &m.error_message {
                    // Provider errors are untrusted text and land on a
                    // terminal too, not only in the TUI transcript.
                    eprintln!("{}", rpi_tui::ansi::sanitize_terminal_text(em));
                }
                last_exit = 1;
            }
            StopReason::Aborted => {
                eprintln!("request aborted");
                last_exit = 1;
            }
            _ => {
                // Print/console write model text straight to stdout, so the
                // same terminal-control filtering the TUI applies is needed
                // here before the bytes reach the user's terminal or pipe.
                let text = rpi_tui::ansi::sanitize_terminal_text(&assistant_text(m));
                let newline = if text.ends_with('\n') { "" } else { "\n" };
                if let Err(error) = write!(out, "{text}{newline}").and_then(|_| out.flush()) {
                    eprintln!("error writing output: {error}");
                    return crate::app::EXIT_RUNTIME;
                }
            }
        }
    }

    if persistence_failed {
        1
    } else {
        last_exit
    }
}

/// `json` mode: emit each harness event as a JSON line on stdout, run the
/// prompts, then emit a terminal `result` line carrying the outcome + final
/// text. Mirrors TS `runPrintMode` (`mode === "json"`) streaming every event.
pub async fn json(
    harness: &AgentHarness,
    _args: &Args,
    initial: Option<String>,
    extra_messages: &[String],
    initial_images: Vec<ImageContent>,
    agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
) -> i32 {
    json_with_harness_events(
        harness,
        initial,
        extra_messages,
        initial_images,
        agent_events,
        Arc::new(emit_json_event),
    )
    .await
}

struct JsonHarnessSubscription(WatchHandle<()>);

impl JsonHarnessSubscription {
    fn start(harness: &AgentHarness, listener: WatchListener) -> Self {
        let mut watch = harness.events().watch(|| ());
        watch.start(listener);
        Self(watch)
    }
}

impl Drop for JsonHarnessSubscription {
    fn drop(&mut self) {
        self.0.unsubscribe();
    }
}

async fn json_with_harness_events(
    harness: &AgentHarness,
    initial: Option<String>,
    extra_messages: &[String],
    initial_images: Vec<ImageContent>,
    agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
    on_harness_event: WatchListener,
) -> i32 {
    let lane: Arc<dyn AgentLane> = harness.lane("main");
    // Register before prompting because RunStart is emitted inline.
    let subscription = JsonHarnessSubscription::start(harness, on_harness_event);

    // The harness bus carries run lifecycle events; the agent receiver carries
    // the native fine-grained stream (turns, message deltas, and tools).
    let (agent_done_tx, mut agent_done_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let agent_event_task = agent_events.map(|mut rx| {
        AbortOnDropHandle::new(tokio::spawn(async move {
            let done_tx = agent_done_tx;
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let terminal = event.is_terminal();
                        emit_agent_event(&event);
                        if terminal {
                            let _ = done_tx.send(());
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }))
    });

    let mut last_exit = 0;
    let mut persistence_failed = false;
    let mut final_outcome: Option<HarnessRunOutcome> = None;

    let mut images = initial_images;
    for prompt in initial.into_iter().chain(extra_messages.iter().cloned()) {
        let task = spawn_batch_prompt(&lane, prompt, std::mem::take(&mut images));
        let result = match AbortOnDropHandle::new(task).await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(error) => Err(format!("JSON run task failed: {error}")),
        };
        let rejected = match result {
            Ok(result) => {
                // The harness resolves after its run outcome, while the
                // broadcast listener may still be scheduling the terminal
                // AgentEnd line. Wait briefly so JSON consumers see the full
                // lifecycle before the final result summary. The timeout is
                // deliberately bounded for custom/older harness emitters.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(250),
                    agent_done_rx.recv(),
                )
                .await;
                last_exit = outcome_exit_code(&result.outcome);
                final_outcome = Some(result.outcome);
                false
            }
            Err(error) => {
                println!("{}", serde_json::json!({"type": "error", "error": error}));
                true
            }
        };
        for failure in lane.take_write_failures() {
            persistence_failed = true;
            println!(
                "{}",
                serde_json::json!({"type":"error","kind":"session_write_failed","error":failure.message,"what":failure.what})
            );
        }
        if rejected {
            return 1;
        }
    }
    drop(subscription);
    if let Some(task) = agent_event_task {
        task.abort();
        let _ = task.await;
    }

    // Terminal result summary.
    let (outcome_str, final_text) = match final_outcome {
        Some(HarnessRunOutcome::Completed { final_message, .. }) => {
            ("completed", Some(assistant_text(&final_message)))
        }
        Some(HarnessRunOutcome::Aborted { final_message, .. }) => {
            ("aborted", Some(assistant_text(&final_message)))
        }
        Some(HarnessRunOutcome::Failed { final_message, .. }) => {
            let t = final_message.as_ref().map(assistant_text);
            ("failed", t)
        }
        Some(HarnessRunOutcome::Suspended { .. }) => ("suspended", None),
        None if last_exit != 0 => ("failed", None),
        None => ("idle", None),
    };
    let mut result_line = serde_json::json!({
        "type": "result",
        "outcome": if persistence_failed{"failed"}else{outcome_str},
        "finalText": final_text,
    });
    if persistence_failed {
        result_line["persistenceFailed"] = true.into();
        last_exit = 1;
    }
    println!("{result_line}");
    last_exit
}

fn emit_agent_event(event: &AgentEvent) {
    println!("{}", agent_event_json(event));
}

/// `rpc` mode: a headless JSONL command loop (the server-side agent).
///
/// Reads one JSON command per line from stdin (`{id?, type, ...}`), drives the
/// `main` lane, and writes one JSON object per line to stdout:
/// - fine-grained `AgentEvent`s via [`agent_event_json`] (each carries `type`),
/// - a `{"type":"response","id":<id>,"status":"ok"|"error",...}` per command.
///
/// Commands: `prompt`, `resume_pending`, and `compact` (drive the lane),
/// `abort`, `get_state`, `set_model`,
/// `set_thinking_level`, `set_active_tools`, `ping`, `stop`. `stop` (or stdin
/// EOF) ends the loop. This is the process `rpi-server` spawns and that
/// `rpi --connect` talks to. Mirrors TS `runRpcMode` / `modes/rpc`.
///
/// The extension `UiDialog` mailbox is bridged over the same channel: the host
/// emits `{"type":"ui_dialog_request","requestId","toolCallId","ui"}`, and the
/// client answers with `{"type":"ui_dialog_response","requestId","answer"}` (or
/// `"cancelled":true`). A `prompt` runs in its own task so this loop keeps
/// reading — that is what lets `abort` and dialog answers arrive mid-run.
pub async fn rpc(
    harness: &AgentHarness,
    mut agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
    model_catalog: Vec<rpi_ai::Model>,
    ui_dialog: rpi_extensions::UiDialogMailbox,
    oauth_snapshot: Option<Arc<rpi_extensions::RegistrySnapshot>>,
    message_updates: crate::args::RpcMessageUpdates,
) -> i32 {
    rpc_with_durable_home(
        harness,
        agent_events.take(),
        model_catalog,
        RpcOptions {
            ui_dialog,
            oauth_snapshot,
            extension_session: None,
            message_updates,
            native_durable: false,
            home: crate::config::AgentHome::process(),
            reload: None,
        },
    )
    .await
}

/// Runtime integrations and policy shared by the stdio and test RPC loops.
pub struct RpcOptions {
    pub ui_dialog: rpi_extensions::UiDialogMailbox,
    pub oauth_snapshot: Option<Arc<rpi_extensions::RegistrySnapshot>>,
    pub extension_session: Option<crate::session::ExtensionSessionCell>,
    pub message_updates: crate::args::RpcMessageUpdates,
    pub native_durable: bool,
    pub home: crate::config::AgentHome,
    pub reload: Option<crate::session::ReloadContext>,
}

/// [`rpc_with_durable`] with the session's explicit agent home, so RPC
/// write/status commands operate on the same home as the running session.
#[allow(clippy::too_many_arguments)]
pub async fn rpc_with_durable_home(
    harness: &AgentHarness,
    mut agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
    model_catalog: Vec<rpi_ai::Model>,
    options: RpcOptions,
) -> i32 {
    let controller = RPC_CONTROLLER.get();
    #[cfg(unix)]
    if let Err(error) = watch_rpc_parent() {
        eprintln!("[rpi] could not watch the RPC controller: {error}");
        return 1;
    }
    rpc_with_native_durable_io(
        harness,
        agent_events.take(),
        model_catalog,
        options,
        crate::rpc::execution::lifecycle_enabled(
            std::env::var_os(crate::rpc::execution::LIFECYCLE_ENV).as_deref(),
        ),
        RpcLifetime {
            local_user_shell: crate::rpc::user_shell::enabled(),
            ..RpcLifetime::stdio(controller)
        },
        tokio::io::BufReader::new(tokio::io::stdin()),
        std::io::stdout(),
    )
    .await
}

#[cfg(unix)]
pub(crate) async fn rpc_host_session<R, W>(
    harness: &AgentHarness,
    events: tokio::sync::broadcast::Receiver<AgentEvent>,
    models: Vec<rpi_ai::Model>,
    context: &crate::session::ReloadContext,
    home: crate::config::AgentHome,
    lifetime: crate::local_host::SessionLifetime,
    (input, output): (R, W),
) where
    R: tokio::io::AsyncBufRead + Unpin,
    W: Write + Send + 'static,
{
    if let Some(reason) = crate::session::dispatch_session_event_async(
        context,
        rpi_plugin_sdk::EventTag::SessionStart,
    )
    .await
    {
        tracing::warn!("extension vetoed Host RPC SessionStart (advisory): {reason}");
    }
    let oauth_snapshot = context.extension_session.lock().unwrap().snapshot_arc();
    rpc_with_native_durable_io(
        harness,
        Some(events),
        models,
        RpcOptions {
            ui_dialog: context.ui_dialog.clone(),
            oauth_snapshot,
            extension_session: Some(context.extension_session.clone()),
            message_updates: context.args.rpc_message_updates,
            native_durable: context.args.native_durable,
            home,
            reload: Some(context.clone()),
        },
        true,
        RpcLifetime {
            // The socket owns this session, not the daemon. Disconnecting
            // cancels the run without binding the daemon to its first client.
            cancel_on_eof: true,
            idle_timeout: lifetime.idle_timeout,
            controller_gone: lifetime.shutdown,
            ..RpcLifetime::default()
        },
        input,
        output,
    )
    .await;
    if let Some(reason) = crate::session::dispatch_session_event_async(
        context,
        rpi_plugin_sdk::EventTag::SessionShutdown,
    )
    .await
    {
        tracing::warn!("extension vetoed Host RPC SessionShutdown (ignored, closing): {reason}");
    }
}

/// Opt-in, payload-free stage markers. An unmatched begin identifies an
/// unfinished await, not its cause. Enqueue completion is NOT pipe delivery.
struct RpcPhaseTiming {
    phase: &'static str,
    started: Option<std::time::Instant>,
}

impl RpcPhaseTiming {
    fn start(enabled: bool, phase: &'static str) -> Self {
        let started = enabled.then(std::time::Instant::now);
        if enabled {
            eprintln!("RPI_RPC_DIAGNOSTICS phase={phase} event=begin");
        }
        Self { phase, started }
    }

    fn finish(self) {
        if let Some(started) = self.started {
            eprintln!(
                "RPI_RPC_DIAGNOSTICS phase={} event=end elapsed_ns={}",
                self.phase,
                started.elapsed().as_nanos()
            );
        }
    }
}

// Never wait for admission on the reader: abort and broker replies must remain
// readable. If even the bounded busy response cannot enqueue, fail transport
// rather than silently lose an outcome or allocate another waiting producer.
/// Shutdown-only run cancellation. The native opt-in path waits for the
/// cooperative in-process terminal boundary and rereads exact durable result
/// evidence before the existing native control drain. Default RPC keeps the
/// historical abort-only behavior; this helper deliberately does not change
/// the explicit `abort` command response path.
async fn abort_for_rpc_shutdown(lane: &Arc<dyn AgentLane>, native_durable: bool) {
    if native_durable {
        let _ = lane.abort_and_reconcile().await;
    } else {
        let _ = lane.abort().await;
    }
}

fn admit_durable_rpc(
    capacity: &Arc<tokio::sync::Semaphore>,
    out: &RpcWriter,
    id: serde_json::Value,
    kind: &str,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    match capacity.clone().try_acquire_owned() {
        Ok(permit) => Some(permit),
        Err(_) => {
            out.try_write_line(&crate::native_durable::rpc_response(
                id,
                kind,
                Err(crate::native_durable::Failure::busy()),
            ));
            None
        }
    }
}

#[cfg(test)]
async fn rpc_with_io<R, W>(
    harness: &AgentHarness,
    agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
    model_catalog: Vec<rpi_ai::Model>,
    ui_dialog: rpi_extensions::UiDialogMailbox,
    oauth_snapshot: Option<Arc<rpi_extensions::RegistrySnapshot>>,
    message_updates: crate::args::RpcMessageUpdates,
    input: R,
    output: W,
) -> i32
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: Write + Send + 'static,
{
    rpc_with_io_and_lifecycle(
        harness,
        agent_events,
        model_catalog,
        ui_dialog,
        oauth_snapshot,
        None,
        message_updates,
        input,
        output,
    )
    .await
}

/// RPC loop with an explicit extension-session cell, so a test can observe the
/// session lifecycle events the loop dispatches.
#[cfg(test)]
async fn rpc_with_io_and_lifecycle<R, W>(
    harness: &AgentHarness,
    agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
    model_catalog: Vec<rpi_ai::Model>,
    ui_dialog: rpi_extensions::UiDialogMailbox,
    oauth_snapshot: Option<Arc<rpi_extensions::RegistrySnapshot>>,
    extension_session: Option<crate::session::ExtensionSessionCell>,
    message_updates: crate::args::RpcMessageUpdates,
    input: R,
    output: W,
) -> i32
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: Write + Send + 'static,
{
    rpc_with_native_durable_io(
        harness,
        agent_events,
        model_catalog,
        RpcOptions {
            ui_dialog,
            oauth_snapshot,
            extension_session,
            message_updates,
            native_durable: false,
            home: crate::config::AgentHome::process(),
            reload: None,
        },
        true,
        RpcLifetime::default(),
        input,
        output,
    )
    .await
}

static RPC_CONTROLLER: std::sync::OnceLock<RpcController> = std::sync::OnceLock::new();

struct RpcController {
    owned: bool,
    #[cfg(unix)]
    parent: nix::unistd::Pid,
    gone: tokio_util::sync::CancellationToken,
}

/// Record the CLI's private stdio RPC policy and the original parent at
/// process startup. The returned token is cancelled on Unix parent exit,
/// and only if the binary actually enters controller-owned stdio RPC.
#[doc(hidden)]
pub fn capture_rpc_controller(
    value: Option<&std::ffi::OsStr>,
) -> tokio_util::sync::CancellationToken {
    RPC_CONTROLLER
        .get_or_init(|| RpcController::new(value))
        .gone
        .clone()
}

// Used only by the stdio RPC endpoint and its --host bridge. Never start
// this process-exit watchdog in the daemon that serves other clients.
#[cfg(unix)]
pub(crate) fn watch_rpc_parent() -> std::io::Result<tokio_util::sync::CancellationToken> {
    if let Some(controller) = RPC_CONTROLLER.get().filter(|c| c.owned) {
        controller.watch_parent()?;
        return Ok(controller.gone.clone());
    }
    Ok(tokio_util::sync::CancellationToken::new())
}

impl RpcController {
    fn new(value: Option<&std::ffi::OsStr>) -> Self {
        Self {
            owned: value == Some(std::ffi::OsStr::new("1")),
            #[cfg(unix)]
            parent: nix::unistd::getppid(),
            gone: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[cfg(unix)]
    fn watch_parent(&self) -> std::io::Result<()> {
        use std::time::Duration;

        let parent = self.parent;
        let gone = self.gone.clone();
        std::thread::Builder::new()
            .name("rpi-rpc-parent".into())
            .spawn(move || {
                while nix::unistd::getppid() == parent {
                    std::thread::sleep(Duration::from_millis(500));
                }
                gone.cancel();
                // A stalled extension or writer can prevent orderly teardown.
                // Give it time to finish, then bound the lifetime of the orphan.
                std::thread::sleep(Duration::from_secs(10));
                // SAFETY: Only this controller-owned process is terminated.
                unsafe { nix::libc::_exit(1) };
            })?;
        Ok(())
    }
}

#[derive(Default)]
struct RpcLifetime {
    local_user_shell: bool,
    cancel_on_eof: bool,
    controller_gone: tokio_util::sync::CancellationToken,
    idle_timeout: Option<std::time::Duration>,
}

impl RpcLifetime {
    fn stdio(controller: Option<&RpcController>) -> Self {
        match controller.filter(|controller| controller.owned) {
            Some(controller) => Self {
                cancel_on_eof: true,
                controller_gone: controller.gone.clone(),
                ..Self::default()
            },
            None => Self::default(),
        }
    }
}

fn child_observation_host(
    session: Option<&crate::session::ExtensionSessionCell>,
) -> Option<Arc<dyn rpi_extensions::RuntimeActionHost>> {
    session
        .and_then(|cell| {
            cell.lock()
                .unwrap_or_else(|e| e.into_inner())
                .action_bridge()
        })
        .filter(|bridge| bridge.is_active())
        .map(|bridge| bridge.clone_host())
        .filter(|host| host.supports_child_observations())
}

async fn rpc_with_native_durable_io<R, W>(
    harness: &AgentHarness,
    mut agent_events: Option<tokio::sync::broadcast::Receiver<AgentEvent>>,
    mut model_catalog: Vec<rpi_ai::Model>,
    options: RpcOptions,
    correlated_execution: bool,
    lifetime: RpcLifetime,
    mut input: R,
    output: W,
) -> i32
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: Write + Send + 'static,
{
    let RpcOptions {
        ui_dialog,
        mut oauth_snapshot,
        extension_session,
        message_updates,
        native_durable,
        home,
        reload,
    } = options;
    let phase_diagnostics =
        std::env::var_os("RPI_RPC_DIAGNOSTICS").is_some_and(|value| value != "0");
    let setup_timing = RpcPhaseTiming::start(phase_diagnostics, "setup_to_ready_enqueue");
    let mut command_tasks: Vec<RetainedRpcTask<()>> = Vec::new();
    let skill_completion = std::sync::OnceLock::new();
    let durable_capacity = Arc::new(tokio::sync::Semaphore::new(
        crate::native_durable::MAX_IN_FLIGHT,
    ));
    let lane: Arc<dyn AgentLane> = harness.lane("main");
    // One blocking writer owns stdout. Producers only enqueue bounded messages,
    // so pipe backpressure never blocks a Tokio worker on IO or a std mutex.
    let (stdout, writer_task, writer_failed) = start_rpc_writer(output, message_updates);
    let writer_task = RetainedRpcTask::new(writer_task, writer_failed.clone());
    let pump_stop = tokio_util::sync::CancellationToken::new();
    let external_tools =
        crate::rpc::external_tools::ExternalTools::new(stdout.clone(), Arc::downgrade(&lane));
    let mut external_names = Vec::new();
    let mut controller_selected_tools = false;
    let mut reclaimed = crate::rpc::reclaimed_drafts::ReclaimedDrafts::default();
    let mut exports = crate::rpc::session_export::Exports::default();
    let file_io_router = crate::session::file_io_router(harness);
    let mut owner = RpcOwner {
        harness,
        file_io: None,
        backend: external_tools.clone(),
        run_cancel: tokio_util::sync::CancellationToken::new(),
        pump_stop: pump_stop.clone(),
        failed: writer_failed.clone(),
        mailbox: ui_dialog.clone(),
        armed: true,
    };

    // Publish generic commit metadata after successful Session appends. The
    // event is intentionally not a durable-state payload: consumers reread
    // the canonical branch and use this only as an invalidation signal.
    let reset_cache = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (commit_tx, mut commit_rx) = tokio::sync::broadcast::channel::<SessionEntryCommit>(256);
    harness
        .session()
        .set_entry_commit_publisher(Some(commit_tx.clone()));
    let commit_task = {
        let out = stdout.clone();
        let reset_cache = reset_cache.clone();
        tokio::spawn(async move {
            while let Some(event) =
                crate::rpc::tool_program_queries::commit_stream_event(commit_rx.recv().await)
            {
                if event["entryType"] == "compaction" && event["lane"] == "main" {
                    reset_cache.store(true, std::sync::atomic::Ordering::Release);
                }
                write_line(&out, &event).await;
            }
        })
    };

    let commit_task = RetainedRpcTask::new(commit_task, pump_stop.clone());

    // Preserve only the pre-observation backlog for existing callers. All live
    // RPC events below come from the identity-bearing execution stream.
    let mut startup_events = Vec::new();
    if let Some(mut events) = agent_events.take() {
        loop {
            match events.try_recv() {
                Ok(event) => startup_events.push(event),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }
    let (execution_observer, mut execution_events) =
        rpi_harness::execution::ExecutionObserver::channel(256, writer_failed.clone());
    let execution_observation =
        crate::rpc::execution::Observation::new(harness, execution_observer.clone());
    let events_ready = tokio_util::sync::CancellationToken::new();
    let event_task = {
        let out = stdout.clone();
        let stop = pump_stop.clone();
        let ready = events_ready.clone();
        let reset_cache = reset_cache.clone();
        tokio::spawn(async move {
            let mut cache = rpi_harness::cache_stats::CacheMissTracker::new();
            tokio::select! {
                _ = ready.cancelled() => {},
                _ = stop.cancelled() => return,
            }
            loop {
                let received = tokio::select! {
                    _ = stop.cancelled() => {
                        while let Ok((event, presentation)) = execution_events.try_recv_with_presentation() {
                            crate::rpc::execution::forward(&out, event, correlated_execution, presentation).await;
                        }
                        break;
                    }
                    event = execution_events.recv_with_presentation() => event,
                };
                let Some((event, presentation)) = received else {
                    break;
                };
                if reset_cache.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    cache.reset();
                }
                let miss = crate::rpc::execution::cache_miss(&mut cache, &event);
                crate::rpc::execution::forward(&out, event, correlated_execution, presentation)
                    .await;
                if let Some(miss) = miss {
                    write_line(&out, &miss).await;
                }
            }
        })
    };
    let event_task = RetainedRpcTask::new(event_task, pump_stop.clone());

    // Bridge the extension `UiDialog` mailbox over the rpc channel so a
    // permission-gate extension can ask the client a question mid-run: we emit
    // `{"type":"ui_dialog_request",…}` and answer it from a
    // `{"type":"ui_dialog_response",…}` on stdin. Without this a headless run
    // leaves the mailbox detached and every `UiDialog` call fails.
    ui_dialog.attach();
    let extension_ui = reload.as_ref().map(|context| {
        Arc::new(crate::rpc::ui_bridge::ExtensionUi::new(
            context.ext_status.clone(),
            context.editor_text.clone(),
        ))
    });
    let dialog_task = {
        let local_bridge = reload
            .as_ref()
            .filter(|_| lifetime.local_user_shell && !harness.has_exact_resources())
            .map(|ctx| ctx.action_bridge.clone());
        let parent_id = harness.session().storage().metadata().id.clone();
        let extension_ui = extension_ui.clone();
        let command_session = extension_session.clone();
        let mailbox = ui_dialog.clone();
        let out = stdout.clone();
        let ready = events_ready.clone();
        let stop = pump_stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = ready.cancelled() => {},
                _ = stop.cancelled() => return,
            }
            let mut shown = std::collections::HashSet::new();
            let mut status_revision = None;
            let mut commands = crate::rpc::ui_bridge::CommandChanges::default();
            let mut side_revision = None;
            loop {
                // A stop signalled during this drain must trigger a final drain.
                let stopping = stop.is_cancelled();
                for notice in mailbox.take_notifications() {
                    let event = crate::remote::protocol::RemoteEvent::ExtensionUiRequest {
                        id: uuid::Uuid::new_v4().to_string(),
                        method: "notify".into(),
                        message: notice.message,
                        notify_type: notice.notify_type,
                    };
                    write_line(&out, &serde_json::to_value(event).unwrap()).await;
                }
                if stopping {
                    break;
                }
                if stop.is_cancelled() {
                    continue;
                }
                // This **is** the external UI in `--remote` mode, so it claims
                // ownership: the local TUI must not also take from the queue.
                mailbox.set_external_takeover(true);
                // Skip plugin-reserved requests: a remote client takes those
                // through `RelayUiDialog`, and consuming them here would leave
                // the question unanswered on both ends.
                while let Some(request) =
                    mailbox.take_pending_filtered(|r| !mailbox.is_reserved(&r.request_id))
                {
                    let event = crate::remote::protocol::RemoteEvent::UiDialogRequest {
                        request_id: request.request_id.clone(),
                        tool_call_id: request.tool_call_id,
                        ui: request.ui,
                    };
                    write_line(&out, &serde_json::to_value(event).unwrap()).await;
                    shown.insert(request.request_id);
                }
                if let Some(ui) = &extension_ui {
                    if commands.changed(ui, command_session.as_ref()) {
                        write_line(
                            &out,
                            &serde_json::json!({"type":"extension_commands_changed"}),
                        )
                        .await;
                    }
                    for event in ui.events(&mut status_revision) {
                        write_line(&out, &event).await;
                    }
                    if ui.workspace_enabled() {
                        let host = local_bridge.as_ref().and_then(|cell| {
                            cell.lock()
                                .ok()?
                                .as_ref()
                                .filter(|bridge| bridge.is_active())
                                .map(|bridge| bridge.clone_host())
                        });
                        if let Some(host) = host {
                            let revision = host.side_question_revision();
                            let identity = Arc::as_ptr(&host) as *const () as usize;
                            if side_revision != Some((identity, revision)) {
                                side_revision = Some((identity, revision));
                                let view = host
                                    .side_question_views()
                                    .into_iter()
                                    .filter(|v| v["sessionId"] == parent_id && v["visible"] == true)
                                    .max_by_key(|v| {
                                        v["focusRevision"].as_u64().unwrap_or_default()
                                    });
                                write_line(&out, &serde_json::json!({"type":"side_question_view", "view":crate::rpc::ui_bridge::side_view(view)})).await;
                            }
                        } else if side_revision.take().is_some() {
                            write_line(
                                &out,
                                &serde_json::json!({"type":"side_question_view", "view":null}),
                            )
                            .await;
                        }
                    } else {
                        side_revision = None;
                    }
                }
                let closed: Vec<String> = shown
                    .iter()
                    .filter(|id| !mailbox.is_pending(id))
                    .cloned()
                    .collect();
                for request_id in closed {
                    shown.remove(&request_id);
                    let event = crate::remote::protocol::RemoteEvent::UiDialogClosed { request_id };
                    write_line(&out, &serde_json::to_value(event).unwrap()).await;
                }
                tokio::select! {
                    _ = stop.cancelled() => {},
                    _ = tokio::time::sleep(std::time::Duration::from_millis(30)) => {}
                }
            }
        })
    };

    let dialog_task = RetainedRpcTask::new(dialog_task, pump_stop.clone());

    // A `prompt` runs in a spawned task so this loop keeps reading stdin while
    // the run is active — otherwise `abort` and `ui_dialog_response` could not
    // be delivered mid-run. Only one prompt may be in flight at a time.
    let run_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Serializes opted-in submission with the final post-run queue check.
    let submitted_prompts = Arc::new(tokio::sync::Mutex::new(
        None::<std::collections::HashSet<String>>,
    ));
    let shell_context = reload
        .as_ref()
        .filter(|_| lifetime.local_user_shell && !harness.has_exact_resources());
    let mut user_shell: Option<crate::rpc::user_shell::UserShell> = None;
    let mut run_task: Option<OwnedRpcRun> = None;
    let mut run_cancel = tokio_util::sync::CancellationToken::new();
    let mut run_stop = tokio_util::sync::CancellationToken::new();
    let mut cancel_on_exit = lifetime.cancel_on_eof;
    let mut native_shutdown_reconciled = false;
    let mut exit_code = 0;

    let binding = match rpi_harness::session::SessionValues::load(harness.session()).await {
        Ok(values) => crate::resource_selection::binding_state(&values),
        Err(error) => {
            eprintln!("resource binding read failed: {error}");
            return 1;
        }
    };
    let package_commands = crate::resource_selection::package_commands(harness);
    let mut ready = rpc_protocol::ready(message_updates);
    if shell_context.is_some() {
        ready["supportedCommands"]
            .as_array_mut()
            .expect("ready lists commands")
            .extend([
                serde_json::json!("get_display_history"),
                serde_json::json!("run_user_shell"),
                serde_json::json!("abort_user_shell"),
                serde_json::json!("complete_editor"),
                serde_json::json!("extension_key"),
                serde_json::json!("extension_prompt"),
                serde_json::json!("side_question_action"),
                serde_json::json!("extension_document_frame"),
                serde_json::json!("read_extension_panels"),
                serde_json::json!("render_markdown"),
            ]);
        ready["supportedEvents"]
            .as_array_mut()
            .expect("ready lists events")
            .extend([
                serde_json::json!("user_shell_progress"),
                serde_json::json!("user_shell_finished"),
            ]);
    }
    if reload.is_some() && !harness.has_exact_resources() {
        ready["supportedCommands"]
            .as_array_mut()
            .expect("ready lists commands")
            .push(serde_json::json!("reload_resources"));
    }
    if extension_ui.is_some() {
        ready["supportedCommands"]
            .as_array_mut()
            .expect("ready lists commands")
            .extend([
                serde_json::json!("configure_extension_ui"),
                serde_json::json!("publish_editor_draft"),
            ]);
    }
    // Exact resource profiles are owned by their caller; the compaction
    // setter persists to `settings.json`, so it follows the same authorization
    // boundary as `set_model_defaults` and `set_http_idle_timeout`.
    if harness.has_exact_resources() {
        ready["supportedCommands"]
            .as_array_mut()
            .expect("ready lists commands")
            .retain(|command| {
                command != "set_model_defaults"
                    && command != "set_http_idle_timeout"
                    && command != "get_http_idle_timeout"
                    && command != "set_compaction_settings"
            });
        ready["compactionSettings"]["scope"] = serde_json::json!("owner-managed");
    }
    let mut session_tools = crate::rpc::session_tools::Calls::default();
    ready["sessionToolsVersion"] = serde_json::json!(1);
    ready["supportedCommands"]
        .as_array_mut()
        .expect("ready lists commands")
        .extend(crate::rpc::session_tools::COMMANDS.map(serde_json::Value::from));
    if child_observation_host(extension_session.as_ref()).is_some() {
        use crate::extensions_actions::{
            child_observation_capabilities, CHILD_OBSERVATION_COMMANDS,
        };
        ready["childAgents"] = child_observation_capabilities();
        ready["supportedCommands"]
            .as_array_mut()
            .expect("ready lists commands")
            .extend(
                CHILD_OBSERVATION_COMMANDS
                    .into_iter()
                    .map(serde_json::Value::from),
            );
    }
    // Advertise active semantics, not merely support. Legacy clients must not
    // receive autonomous settlements that can clear another request's admission.
    if !correlated_execution {
        ready["semantics"]
            .as_object_mut()
            .unwrap()
            .remove("executionLifecycle");
    }
    // Keep the static advertisement (`command`, `field`) from protocol::ready
    // and add the live base and effective values the Web Settings UI reads on
    // attach. Base and effective differ when a per-model override is active.
    let base = harness.base_compaction_settings();
    let effective = harness.compaction_settings();
    let advertised = ready["compactionSettings"]
        .as_object_mut()
        .expect("ready advertises compaction settings");
    for (key, value) in [
        ("enabled", serde_json::json!(base.enabled)),
        ("reserveTokens", serde_json::json!(base.reserve_tokens)),
        (
            "keepRecentTokens",
            serde_json::json!(base.keep_recent_tokens),
        ),
    ] {
        advertised.insert(key.into(), value);
    }
    for (key, value) in [
        ("effectiveEnabled", serde_json::json!(effective.enabled)),
        (
            "effectiveReserveTokens",
            serde_json::json!(effective.reserve_tokens),
        ),
        (
            "effectiveKeepRecentTokens",
            serde_json::json!(effective.keep_recent_tokens),
        ),
    ] {
        advertised.insert(key.into(), value);
    }
    ready["durable"] =
        crate::native_durable::experimental_epoch::capabilities_for(harness, native_durable);
    ready["resourceState"] = serde_json::json!({
        "version": 1, "enabled": harness.has_exact_resources(), "command": "get_resource_state",
        "maxSnapshotBytes": crate::resource_selection::MAX_STATE_BYTES,
        "changes": "restart-required", "setActiveTools": if harness.has_exact_resources() { "unsupported" } else { "legacy" },
        "configureExternalTools": if harness.has_exact_resources() { "unsupported" } else { "supported" },
        "automaticPersistenceRecovery": false, "hotApply": false,
        "packageScopes": ["project", "global"], "defaultPackageScope": "project",
        "transition": crate::resource_selection::transition_capability(),
        "binding": binding
    });
    if harness.has_exact_resources() {
        if let Ok(state) = crate::resource_selection::get_resource_state(harness).await {
            for key in [
                "hostId",
                "host",
                "sessionId",
                "selection",
                "binding",
                "transition",
            ] {
                ready["resourceState"][key] = state[key].clone();
            }
        } else {
            ready["resourceState"]["enabled"] = serde_json::json!(false);
        }
    }
    let live_review = harness.has_exact_resources()
        && ready["resourceState"]["enabled"] == true
        && reload
            .as_ref()
            .is_some_and(crate::rpc::live_access::supported);
    if live_review {
        ready["supportedCommands"]
            .as_array_mut()
            .expect("ready lists commands")
            .extend([
                serde_json::json!("get_live_tool_access"),
                serde_json::json!("set_live_tool_access"),
            ]);
    }
    // Exact resource profiles are restart-only. Other RPC sessions service
    // the same plugin mailbox as the TUI, without blocking the calling plugin.
    let plugin_reload = reload.as_ref().filter(|_| !harness.has_exact_resources());
    let (reload_tx, mut reload_rx) = tokio::sync::watch::channel(());
    let reload_mailbox = plugin_reload.map(|context| {
        context.mailbox.install_coalesced(reload_tx);
        RpcReloadMailbox(context.mailbox.clone())
    });
    let mut reload_pending = false;
    write_line(&stdout, &ready).await;
    for event in startup_events {
        write_agent_event(&stdout, &event).await;
    }
    events_ready.cancel();
    setup_timing.finish();

    'requests: loop {
        // Keep the frame reader pinned while reaping tasks. A partial frame has
        // already consumed bytes and must survive a settlement notification.
        let incoming = crate::rpc::framing::read_frame(&mut input);
        tokio::pin!(incoming);
        let mut idle_deadline = None;
        let line = loop {
            let idle = run_task.is_none() && command_tasks.is_empty();
            let deadline = if idle {
                lifetime.idle_timeout.map(|timeout| {
                    *idle_deadline.get_or_insert_with(|| tokio::time::Instant::now() + timeout)
                })
            } else {
                idle_deadline = None;
                None
            };
            // Keep reading frames (including aborts and UI replies) while the
            // plugin that requested the reload is still running. Controller
            // tools survive the reload, so they never block it.
            let can_reload = reload_pending
                && !run_active.load(std::sync::atomic::Ordering::Acquire)
                && command_tasks.iter().all(|task| task.is_finished())
                && !user_shell
                    .as_ref()
                    .is_some_and(crate::rpc::user_shell::UserShell::is_active);
            let reloading = can_reload
                && !writer_failed.is_cancelled()
                && lane
                    .snapshot()
                    .await
                    .is_ok_and(|state| state.active.is_none());
            if reloading {
                // Acknowledge all signals up to this snapshot. Changes
                // during reload must still trigger a subsequent pass.
                reload_pending = false;
                reload_rx.borrow_and_update();
                let outcome = rpc_reload_resources(
                    harness,
                    plugin_reload.expect("pending plugin reload has a context"),
                    (controller_selected_tools || !external_names.is_empty())
                        .then_some(external_names.as_slice()),
                    &mut oauth_snapshot,
                    &mut model_catalog,
                )
                .await;
                if let Some(ui) = &extension_ui {
                    ui.reload_finished();
                }
                eprintln!("[rpi] reload: {}", outcome.summary);
                for detail in outcome.details {
                    eprintln!("[rpi] reload: {detail}");
                }
            }
            tokio::select! {
                biased;
                _ = lifetime.controller_gone.cancelled() => {
                    cancel_on_exit = true;
                    break 'requests;
                }
                _ = writer_failed.cancelled() => {
                    cancel_on_exit = true;
                    break 'requests;
                }
                Ok(()) = async {
                    // Let queued frames and shutdown run before a reload
                    // requested by a plugin during the last registration.
                    if reloading {
                        tokio::task::yield_now().await;
                    }
                    reload_rx.changed().await
                }, if plugin_reload.is_some() && !reload_pending => {
                    reload_pending = true;
                }
                line = &mut incoming => break line,
                result = async { run_task.as_mut().unwrap().await }, if (lifetime.idle_timeout.is_some() || reload_pending) && run_task.is_some() => {
                    run_task = None;
                    if let Err(error) = result {
                        eprintln!("[rpi] rpc prompt task failed: {error}");
                        exit_code = 1;
                    }
                }
                _ = async { command_tasks.last_mut().unwrap().await }, if (lifetime.idle_timeout.is_some() || reload_pending) && !command_tasks.is_empty() => {
                    command_tasks.pop();
                }
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    write_line(&stdout, &serde_json::json!({
                        "type": "host_idle_timeout",
                        "idleTimeoutSeconds": lifetime.idle_timeout.unwrap().as_secs(),
                    })).await;
                    break 'requests;
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)),
                    if reload_pending && idle => {}
            }
        };
        let line = match line {
            Ok(Some(line)) => line,
            Ok(None) => break, // EOF
            Err(error) => {
                eprintln!("[rpi] rpc stdin error: {error}");
                run_cancel.cancel();
                abort_for_rpc_shutdown(&lane, native_durable).await;
                if native_durable {
                    native_shutdown_reconciled = true;
                }
                external_tools.shutdown();
                writer_failed.cancel();
                cancel_on_exit = true;
                break;
            }
        };
        let raw_line = match std::str::from_utf8(&line) {
            Ok(line) => line,
            Err(_) => {
                run_cancel.cancel();
                abort_for_rpc_shutdown(&lane, native_durable).await;
                if native_durable {
                    native_shutdown_reconciled = true;
                }
                external_tools.shutdown();
                writer_failed.cancel();
                cancel_on_exit = true;
                break;
            }
        };
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                write_line(
                    &stdout,
                    &rpc_protocol::response(
                        None,
                        "invalid_request",
                        Err(format!("invalid json: {error}")),
                    ),
                )
                .await;
                continue;
            }
        };
        let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let kind = msg
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if crate::rpc::session_tools::COMMANDS.contains(&kind.as_str()) {
            use crate::rpc::session_tools::Job;
            let busy = run_active.load(std::sync::atomic::Ordering::Acquire);
            match session_tools.dispatch(harness, msg, &stdout, busy) {
                Ok(Job::Pending(task, signal)) => {
                    command_tasks.retain(|task| !task.is_finished());
                    command_tasks.push(RetainedRpcTask::new(task, signal));
                }
                Ok(Job::Immediate(value)) => {
                    write_line(
                        &stdout,
                        &rpc_protocol::response(Some(id), &kind, Ok(Some(value))),
                    )
                    .await
                }
                Err(error) => {
                    write_line(
                        &stdout,
                        &rpc_protocol::response(Some(id), &kind, Err(error)),
                    )
                    .await
                }
            }
            continue;
        }
        if crate::extensions_actions::CHILD_OBSERVATION_COMMANDS.contains(&kind.as_str()) {
            let result = crate::native_durable::parse_json(raw_line)
                .map_err(|error| error.to_string())
                .and_then(|request| {
                    let host = child_observation_host(extension_session.as_ref())
                        .ok_or("child agent observations require a native extension host")?;
                    host.child_observations(&harness.session().storage().metadata().id, request)
                });
            write_line(
                &stdout,
                &rpc_protocol::response(Some(id), &kind, result.map(Some)),
            )
            .await;
            continue;
        }

        if matches!(
            kind.as_str(),
            "get_durable_state" | "durable_mutate" | "get_durable_request" | "get_durable_runs"
        ) {
            // Reparse raw frames: Value alone has already lost duplicate keys.
            let parsed = crate::native_durable::parse_json(raw_line);
            let safe_id = if serde_json::to_vec(&id).map_or(true, |v| v.len() > 4096) {
                serde_json::Value::Null
            } else {
                id.clone()
            };
            let Some(permit) =
                admit_durable_rpc(&durable_capacity, &stdout, safe_id.clone(), &kind)
            else {
                continue;
            };
            let owner = harness.clone();
            let out = stdout.clone();
            command_tasks.retain(|task| !task.is_finished());
            command_tasks.push(RetainedRpcTask::new(
                tokio::spawn(async move {
                    let _permit = permit;
                    let result = match parsed {
                        Ok(request) => {
                            crate::native_durable::rpc(&owner, &request, native_durable).await
                        }
                        Err(error) => Err(error),
                    };
                    write_line(
                        &out,
                        &crate::native_durable::rpc_response(safe_id, &kind, result),
                    )
                    .await;
                }),
                writer_failed.clone(),
            ));
            continue;
        }

        if kind == "get_resource_state" && serde_json::to_vec(&id).map_or(true, |v| v.len() > 4096)
        {
            write_line(
                &stdout,
                &rpc_protocol::response(
                    None,
                    &kind,
                    Err("resource state request id exceeds 4096 bytes".into()),
                ),
            )
            .await;
            continue;
        }
        if kind != "prompt" && rpc_protocol::SUPPORTED_COMMANDS.contains(&kind.as_str()) {
            let result = match serde_json::from_value::<rpc_protocol::Request>(msg.clone()) {
                Ok(rpc_protocol::Request {
                    command: rpc_protocol::Command::GetMessages(request),
                    ..
                }) => Some(crate::rpc::message_queries::messages(&lane, harness, request).await),
                Ok(rpc_protocol::Request {
                    command: rpc_protocol::Command::StopRunIfCurrent { run_id },
                    ..
                }) => {
                    // Reader-wide cancellation could affect a successor that is
                    // still waiting for admission. Only signal the matching lease.
                    Some(if run_id.is_empty() {
                        Err("runId is required".into())
                    } else {
                        harness
                            .stop_run_if_current(&run_id)
                            .map(|stopped| serde_json::json!({"runId":run_id,"stopped":stopped}))
                            .map_err(|error| error.to_string())
                    })
                }
                Ok(rpc_protocol::Request {
                    command:
                        rpc_protocol::Command::QueuePromptIfCurrent {
                            message,
                            run_id,
                            deliver_as,
                        },
                    ..
                }) => Some(
                    if message.trim().is_empty() || message.len() > 32768 || run_id.is_empty() {
                        Err("expected a non-empty runId and message up to 32 KiB".into())
                    } else {
                        let user = UserMessage::new(message, rpc_now_ms()).into();
                        let queue = deliver_as.queue();
                        harness
                            .queue_prompt_if_current(user, queue, &run_id)
                            .await
                            .map(|queued| {
                                let mut data = queued_prompt_receipt(&queued.entry_id, queue);
                                data["runId"] = run_id.into();
                                data
                            })
                            .map_err(|error| error.to_string())
                    },
                ),
                // The remaining handlers below still consume the original frame.
                Ok(_) => None,
                Err(_) => Some(Err("invalid command payload".to_string())),
            };
            if let Some(result) = result {
                write_line(
                    &stdout,
                    &rpc_protocol::response(Some(id.clone()), &kind, result.map(Some)),
                )
                .await;
                continue;
            }
        }

        match kind.as_str() {
            "ui_dialog_response" => {
                let request_id = msg
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let result = if msg
                    .get("cancelled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    ui_dialog.cancel(&request_id)
                } else {
                    let answer = msg
                        .get("answer")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    ui_dialog.respond(&request_id, answer)
                };
                if msg.get("id").is_some() {
                    let response = match result {
                        Ok(()) => rpc_protocol::response(
                            Some(id),
                            "ui_dialog_response",
                            Ok(Some(
                                serde_json::json!({"accepted":true,"requestId":request_id}),
                            )),
                        ),
                        Err(error) => {
                            rpc_protocol::response(Some(id), "ui_dialog_response", Err(error))
                        }
                    };
                    write_line(&stdout, &response).await;
                } else if let Err(error) = result {
                    eprintln!("[rpi] ui_dialog_response: {error}");
                }
                continue;
            }
            "execute_command" => {
                if native_durable
                    && msg
                        .get("command")
                        .and_then(|v| v.as_str())
                        .is_some_and(|name| name.trim_start_matches('/') == "durable")
                {
                    let Some(permit) = admit_durable_rpc(
                        &durable_capacity,
                        &stdout,
                        id.clone(),
                        "execute_command",
                    ) else {
                        continue;
                    };
                    let owner = harness.clone();
                    // The legacy typed outer Request has already validated args
                    // as a string (or absent). Preserve its existing error shape.
                    let args = msg
                        .get("args")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let out = stdout.clone();
                    command_tasks.retain(|task| !task.is_finished());
                    command_tasks.push(RetainedRpcTask::new(
                        tokio::spawn(async move {
                            let _permit = permit;
                            let result = crate::native_durable::command(&owner, &args).await;
                            write_line(
                                &out,
                                &crate::native_durable::rpc_response(id, "execute_command", result),
                            )
                            .await;
                        }),
                        writer_failed.clone(),
                    ));
                    continue;
                }
                command_tasks.retain(|task| !task.is_finished());
                // Pin the session image across the blocking callback and resolve
                // a live name before queueing, so a replacement cannot steal it.
                let session = extension_session
                    .as_ref()
                    .and_then(|cell| cell.lock().ok().map(|s| s.clone()));
                let snapshot = session
                    .as_ref()
                    .and_then(|s| s.snapshot_arc())
                    .or_else(|| oauth_snapshot.clone());
                let live = snapshot
                    .as_ref()
                    .and_then(|s| s.live_command(msg["command"].as_str()?));
                let request = msg.clone();
                let out = stdout.clone();
                command_tasks.push(RetainedRpcTask::new(
                    tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            let _session = session;
                            if let Some(command) = live {
                                return invoke_live_command(&command, &request);
                            }
                            rpc_execute_static_command(snapshot.as_deref(), &request)
                        })
                        .await
                        .unwrap_or_else(|_| Err("command task failed".into()));
                        write_line(
                            &out,
                            &rpc_protocol::response(Some(id), "execute_command", result.map(Some)),
                        )
                        .await;
                    }),
                    writer_failed.clone(),
                ));
                continue;
            }
            "run_user_shell" | "abort_user_shell" if shell_context.is_none() => {
                write_line(
                    &stdout,
                    &rpc_protocol::response(
                        Some(id),
                        &kind,
                        Err("User shell is unavailable for this native connection".into()),
                    ),
                )
                .await;
                continue;
            }
            "run_user_shell" => {
                let result = if user_shell
                    .as_ref()
                    .is_some_and(crate::rpc::user_shell::UserShell::is_active)
                {
                    Err("A user shell command is already running".into())
                } else {
                    let context = shell_context.expect("shell requests require a local connection");
                    crate::rpc::user_shell::UserShell::start(
                        &msg,
                        harness.clone(),
                        lane.clone(),
                        context.shell_execution_env(),
                        context.cwd.clone(),
                        stdout.clone(),
                    )
                    .map(|shell| {
                        let receipt = serde_json::json!({"shellId":shell.id()});
                        user_shell = Some(shell);
                        Some(receipt)
                    })
                };
                write_line(&stdout, &rpc_protocol::response(Some(id), &kind, result)).await;
                continue;
            }
            "abort_user_shell" => {
                let shell = user_shell
                    .as_ref()
                    .filter(|shell| shell.is_active() && msg["shellId"] == shell.id());
                if let Some(shell) = shell {
                    shell.cancel();
                }
                write_line(
                    &stdout,
                    &rpc_protocol::response(
                        Some(id),
                        &kind,
                        Ok(Some(serde_json::json!({"aborted":shell.is_some()}))),
                    ),
                )
                .await;
                continue;
            }
            "navigate" | "reload_resources"
                if user_shell
                    .as_ref()
                    .is_some_and(crate::rpc::user_shell::UserShell::is_active) =>
            {
                write_line(
                    &stdout,
                    &rpc_protocol::response(
                        Some(id),
                        &kind,
                        Err("Wait for the user shell command before changing the session".into()),
                    ),
                )
                .await;
                continue;
            }
            "stop" => {
                if let Some(shell) = &user_shell {
                    shell.cancel();
                }
                cancel_on_exit = true;
                run_cancel.cancel();
                abort_for_rpc_shutdown(&lane, native_durable).await;
                if native_durable {
                    native_shutdown_reconciled = true;
                }
                external_tools.shutdown();
                write_line(
                    &stdout,
                    &rpc_protocol::response(
                        Some(id.clone()),
                        "stop",
                        Ok(Some(serde_json::json!({"stopped": true}))),
                    ),
                )
                .await;
                break;
            }
            "prompt" | "resume_pending" | "compact" | "invoke_package_command" => {
                // Cover the gap before the spawned direct call acquires its lane,
                // and the gap between a cancellation request and settlement.
                if session_tools.pending() {
                    write_line(
                        &stdout,
                        &rpc_protocol::response(
                            Some(id),
                            &kind,
                            Err("session busy with a direct tool call".into()),
                        ),
                    )
                    .await;
                    continue;
                }
                let msg = if kind == "invoke_package_command" {
                    match package_commands.render(&msg) {
                        Ok(prompt) => serde_json::json!({"type":"prompt", "message":prompt}),
                        Err(error) => {
                            write_line(
                                &stdout,
                                &rpc_protocol::response(Some(id), &kind, Err(error)),
                            )
                            .await;
                            continue;
                        }
                    }
                } else {
                    msg
                };
                let resume = kind == "resume_pending";
                let compact = kind == "compact";
                let behavior = (kind == "prompt")
                    .then(|| msg.get("streamingBehavior"))
                    .flatten()
                    .filter(|value| !value.is_null())
                    .map(|value| {
                        serde_json::from_value::<rpc_protocol::PromptStreamingBehavior>(
                            value.clone(),
                        )
                    });
                let behavior = match behavior.transpose() {
                    Ok(behavior) => behavior,
                    Err(_) => {
                        write_line(
                            &stdout,
                            &rpc_protocol::response(
                                Some(id),
                                &kind,
                                Err("streamingBehavior must be steer or followUp".into()),
                            ),
                        )
                        .await;
                        continue;
                    }
                };
                let return_run_id = kind == "prompt" && msg["returnRunId"] == true;
                if return_run_id && (behavior.is_some() || msg["requireActive"] == true) {
                    write_line(
                        &stdout,
                        &rpc_protocol::response(
                            Some(id),
                            &kind,
                            Err("returnRunId requires an idle prompt".into()),
                        ),
                    )
                    .await;
                    continue;
                }
                let require_active = kind == "prompt"
                    && msg.get("requireActive").and_then(|v| v.as_bool()) == Some(true);
                #[cfg(test)]
                steer_gap_test::pause(id.as_str().unwrap_or_default()).await;
                let mut submitted = submitted_prompts.lock().await;
                // `requireActive`: a steer meant for the running turn must
                // not start a run of its own when the turn ended an instant ago, between
                // the inactive mark and `agent_settled`. The run task clears `run_active`
                // while holding `submitted`, so only a check made under that lock cannot
                // be overtaken by the clear and then start a run with the swap below.
                if require_active && !run_active.load(std::sync::atomic::Ordering::Acquire) {
                    drop(submitted);
                    write_line(
                        &stdout,
                        &rpc_protocol::response(
                            Some(id),
                            &kind,
                            Err("no active run to steer".into()),
                        ),
                    )
                    .await;
                    continue;
                }
                if run_active.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    let result = if let ("prompt", Some(behavior), Some(entries)) =
                        (kind.as_str(), behavior, submitted.as_mut())
                    {
                        if run_cancel.is_cancelled() || run_stop.is_cancelled() {
                            Err("the active run is stopping".into())
                        } else {
                            match rpc_validate_prompt(&lane, msg, &run_cancel).await {
                                Ok(content) => {
                                    rpc_queue_prompt(
                                        &lane,
                                        harness,
                                        content,
                                        behavior,
                                        require_active,
                                        entries,
                                    )
                                    .await
                                }
                                Err(error) => Err(error),
                            }
                        }
                    } else {
                        Err("a run is already active".into())
                    };
                    drop(submitted);
                    write_line(
                        &stdout,
                        &rpc_protocol::response(Some(id.clone()), &kind, result.map(Some)),
                    )
                    .await;
                    continue;
                }
                drop(submitted);
                if let Some(task) = run_task.take() {
                    let _ = task.await;
                }
                run_cancel = tokio_util::sync::CancellationToken::new();
                run_stop = tokio_util::sync::CancellationToken::new();
                owner.run_cancel = run_cancel.clone();
                let cancel_task = run_cancel.clone();
                let stop_task = run_stop.clone();
                // Resuming spends the tokens the interrupted run never did, so it
                // only proceeds when recovery actually left a pending run.
                if resume && !lane.has_pending_resume().await {
                    run_active.store(false, std::sync::atomic::Ordering::Release);
                    write_line(
                        &stdout,
                        &rpc_protocol::response(
                            Some(id),
                            "resume_pending",
                            Ok(Some(serde_json::json!({"resumed": false}))),
                        ),
                    )
                    .await;
                    continue;
                }
                let lane_task = Arc::clone(&lane);
                let harness_task = harness.clone();
                let out_task = stdout.clone();
                let active_task = Arc::clone(&run_active);
                let submitted_task = Arc::clone(&submitted_prompts);
                let flush_events = execution_observer.clone();
                let lifecycle_session = extension_session.clone();
                let instructions = msg
                    .get("customInstructions")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                // The run slot includes validation. Reader/control traffic keeps
                // flowing while the single bounded blocking worker decodes.
                // Rejections receive ONE failed prompt response, no acceptance,
                // no model call, no user persistence, and no agent_settled.
                run_task = Some(OwnedRpcRun::new(
                    tokio::spawn(async move {
                        #[cfg(test)]
                        let _finished =
                            crate::rpc::prompt_content::validation_test_hook::for_command(&msg)
                                .map(crate::rpc::prompt_content::validation_test_hook::RunFinished);
                        let validation_timing =
                            RpcPhaseTiming::start(phase_diagnostics, "validation");
                        let content = if resume || compact {
                            Ok(crate::rpc::prompt_content::ParsedPrompt::Legacy(
                                String::new(),
                            ))
                        } else {
                            rpc_validate_prompt(&lane_task, msg, &cancel_task).await
                        };
                        validation_timing.finish();
                        use rpi_harness::agent_harness::StreamingPromptAdmission;
                        let mut execution_request =
                            rpi_harness::execution::ExecutionRequest::new(id.clone())
                                .with_admission_cancellation(stop_task.clone());
                        let mut receipt = serde_json::json!({"accepted": true});
                        let prepared = async {
                            let content = content?;
                            let admission = if return_run_id {
                                let (run_id, run) = execution_request
                                    .scope(
                                        harness_task.admit_idle_prompt(rpc_prompt_message(content)),
                                    )
                                    .await
                                    .map_err(|error| error.to_string())?;
                                receipt["runId"] = run_id.into();
                                Some(StreamingPromptAdmission::Started(run))
                            } else if let Some(behavior) = behavior {
                                Some(
                                    execution_request
                                        .scope(harness_task.admit_streaming_prompt(
                                            rpc_prompt_message(content),
                                            behavior.queue(),
                                            &cancel_task,
                                        ))
                                        .await
                                        .map_err(|error| error.to_string())?,
                                )
                            } else {
                                return Ok((Some(content), None));
                            };
                            Ok((None, admission))
                        }
                        .await;
                        let (content, admission) = match prepared {
                            Ok(prepared) => prepared,
                            Err(error) => {
                                active_task.store(false, std::sync::atomic::Ordering::Release);
                                #[cfg(test)]
                                if let Some(finished) = &_finished {
                                    finished.0.observe_terminal(&active_task);
                                }
                                write_line(
                                    &out_task,
                                    &rpc_protocol::response(Some(id), &kind, Err(error)),
                                )
                                .await;
                                return;
                            }
                        };
                        let mut submitted = submitted_task.lock().await;
                        let (native_run, streaming_run) = match admission {
                            Some(StreamingPromptAdmission::Queued { entry_id, run_id }) => {
                                let queue =
                                    behavior.expect("queued prompts specify delivery").queue();
                                receipt = queued_prompt_receipt(&entry_id, queue);
                                *submitted = Some(std::collections::HashSet::from([entry_id]));
                                execution_request =
                                    rpi_harness::execution::ExecutionRequest::autonomous()
                                        .with_admission_cancellation(stop_task);
                                (Some(run_id), None)
                            }
                            Some(StreamingPromptAdmission::Started(run)) => {
                                receipt["disposition"] = "started".into();
                                *submitted = Some(Default::default());
                                (None, Some(run))
                            }
                            None => {
                                if !compact {
                                    *submitted = Some(Default::default());
                                }
                                (None, None)
                            }
                        };
                        drop(submitted);
                        let pending_settlement =
                            crate::rpc::execution::PendingSettlement::new(out_task.failure());
                        write_line(
                            &out_task,
                            &rpc_protocol::response(Some(id.clone()), &kind, Ok(Some(receipt))),
                        )
                        .await;
                        let outcome_cancel = cancel_task.clone();
                        let execute_timing = RpcPhaseTiming::start(phase_diagnostics, "execute");
                        let mut result = if let Some(run_id) = &native_run {
                            tokio::select! {
                                biased;
                                _ = cancel_task.cancelled() => Err("Operation aborted".into()),
                                idle = lane_task.wait_for_idle() => match idle {
                                    Ok(()) => harness_task.get_result(run_id).await
                                        .map(|result| result.map(prompt_run_json).unwrap_or_default())
                                        .map_err(|error| error.to_string()),
                                    Err(error) => Err(error.to_string()),
                                }
                            }
                        } else if let Some(run) = streaming_run {
                            execution_request
                                .scope(rpc_run_cancellable(
                                    &harness_task,
                                    &lane_task,
                                    cancel_task,
                                    &execution_request,
                                    async {
                                        run.await
                                            .map(prompt_run_json)
                                            .map_err(|error| error.to_string())
                                    },
                                ))
                                .await
                                .map(|(mut result, reclaimed)| {
                                    if let Some(reclaimed) = reclaimed {
                                        result["reclaimed"] = reclaimed_payload(&reclaimed);
                                    }
                                    result
                                })
                        } else if compact {
                            if let Some(session) = lifecycle_session.as_ref() {
                                if let Some(reason) =
                                    crate::session::dispatch_session_event_from_cell(
                                        session,
                                        rpi_plugin_sdk::EventTag::SessionBeforeCompact,
                                    )
                                    .await
                                {
                                    tracing::warn!(
                                        %reason,
                                        "extension vetoed SessionBeforeCompact (advisory)"
                                    );
                                }
                            }
                            let result = execution_request
                                .scope(rpc_compact_cancellable(
                                    &harness_task,
                                    &lane_task,
                                    instructions,
                                    cancel_task,
                                    &execution_request,
                                ))
                                .await;
                            if result
                                .as_ref()
                                .ok()
                                .and_then(|value| value.get("outcome"))
                                .and_then(serde_json::Value::as_str)
                                == Some("compacted")
                            {
                                if let Some(session) = lifecycle_session.as_ref() {
                                    if let Some(reason) =
                                        crate::session::dispatch_session_event_from_cell(
                                            session,
                                            rpi_plugin_sdk::EventTag::SessionCompact,
                                        )
                                        .await
                                    {
                                        tracing::warn!(
                                            %reason,
                                            "extension vetoed SessionCompact (advisory)"
                                        );
                                    }
                                }
                            }
                            result
                        } else if resume {
                            execution_request
                                .scope(rpc_resume_cancellable(
                                    &harness_task,
                                    &lane_task,
                                    cancel_task,
                                    &execution_request,
                                ))
                                .await
                        } else {
                            execution_request
                                .scope(rpc_prompt_cancellable(
                                    &harness_task,
                                    &lane_task,
                                    content.expect("an RPC-owned prompt has validated content"),
                                    cancel_task,
                                    &execution_request,
                                ))
                                .await
                        };
                        execute_timing.finish();
                        let (mut submitted, pending_resume) = loop {
                            let flush_timing =
                                RpcPhaseTiming::start(phase_diagnostics, "event_flush");
                            flush_events.flush().await;
                            flush_timing.finish();
                            let resume_timing =
                                RpcPhaseTiming::start(phase_diagnostics, "pending_resume");
                            let pending_resume = lane_task.has_pending_resume().await;
                            resume_timing.finish();
                            let submitted = submitted_task.lock().await;
                            let can_continue = !outcome_cancel.is_cancelled()
                                && !execution_request.admission_cancelled()
                                && !pending_resume
                                && result
                                    .as_ref()
                                    .ok()
                                    .and_then(|value| value["outcome"].as_str())
                                    .is_some_and(|outcome| outcome == "completed");
                            let Some(entries) = submitted
                                .as_ref()
                                .filter(|entries| {
                                    can_continue
                                        && !entries.is_empty()
                                        && harness_task.has_queued_prompt(entries)
                                })
                                .cloned()
                            else {
                                break (submitted, pending_resume);
                            };
                            drop(submitted);
                            let next = execution_request
                                .scope(rpc_run_cancellable(
                                    &harness_task,
                                    &lane_task,
                                    outcome_cancel.clone(),
                                    &execution_request,
                                    async {
                                        harness_task
                                            .run_queued_prompt(&entries)
                                            .await
                                            .map(|result| result.map(prompt_run_json))
                                            .map_err(|error| error.to_string())
                                    },
                                ))
                                .await;
                            match next {
                                Ok((Some(mut value), reclaimed)) => {
                                    if let Some(reclaimed) = reclaimed {
                                        value["reclaimed"] = reclaimed_payload(&reclaimed);
                                    }
                                    result = Ok(value);
                                }
                                // Queue editing can remove the last entry after the read above.
                                Ok((None, _)) => {}
                                Err(error) => result = Err(error),
                            }
                        };
                        if native_run.is_some() {
                            // The original and any continuation have their own
                            // autonomous, correlated settlements.
                            *submitted = None;
                            active_task.store(false, std::sync::atomic::Ordering::Release);
                            pending_settlement.complete();
                            return;
                        }
                        let (outcome, aborted, error) = match &result {
                            Ok(value) => {
                                let outcome = value
                                    .get("outcome")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("completed")
                                    .to_string();
                                let error = value
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_owned);
                                (outcome.clone(), outcome == "aborted", error)
                            }
                            Err(error)
                                if outcome_cancel.is_cancelled()
                                    || execution_request.admission_cancelled() =>
                            {
                                ("aborted".to_string(), true, Some(error.clone()))
                            }
                            Err(ref error) => ("failed".to_string(), false, Some(error.clone())),
                        };
                        let summary = result
                            .as_ref()
                            .ok()
                            .and_then(|value| value.get("summary"))
                            .cloned();
                        let settled = serde_json::json!({
                            "type": "agent_settled",
                            "requestId": id,
                            "executionId": execution_request.last_execution().map(|e| e.execution_id),
                            "lane": "main",
                            "finalText": result.as_ref().ok().and_then(|value| value.get("finalText")),
                            "runId": result.as_ref().ok().and_then(|value| value.get("runId")),
                            "outcome": outcome,
                            "aborted": aborted,
                            "error": error,
                            "summary": summary,
                            "pendingResume": pending_resume,
                            // Present when this settlement also aborted a run:
                            // the queue the abort reclaimed, so nothing staged
                            // is silently swallowed.
                            "reclaimed": result
                                .as_ref()
                                .ok()
                                .and_then(|value| value.get("reclaimed"))
                                .cloned(),
                        });
                        // Settlement is the client's permission to start the next
                        // run. Finish cleanup and release admission BEFORE publishing
                        // it: the independent writer can expose an enqueued event
                        // immediately. The dispatcher still joins this retained task
                        // before starting its successor, preserving output ordering.
                        // Tool/dialog owners close their own requests. A global
                        // cancel_all here could cancel an autonomous successor's
                        // question after this operation released its lease.
                        *submitted = None;
                        active_task.store(false, std::sync::atomic::Ordering::Release);
                        drop(submitted);
                        #[cfg(test)]
                        if let Some(finished) = &_finished {
                            finished.0.observe_terminal(&active_task);
                        }
                        let enqueue_timing =
                            RpcPhaseTiming::start(phase_diagnostics, "settled_enqueue");
                        write_line(&out_task, &settled).await;
                        enqueue_timing.finish();
                        pending_settlement.complete();
                    }),
                    run_cancel.clone(),
                ));
                continue;
            }
            _ => {}
        }

        // A plugin can refresh models independently of reload_resources. Read
        // the session catalog and keep selection atomic with its publication.
        let model_selection = if let Some(context) = reload.as_ref().filter(|_| {
            matches!(
                kind.as_str(),
                "get_available_models" | "get_auth_status" | "set_model" | "set_model_defaults"
            )
        }) {
            let selection = context.action_host.model_selection.lock().await;
            model_catalog = context
                .catalog
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            Some(selection)
        } else {
            None
        };
        let result = match kind.as_str() {
            "stop_run" => {
                // Fence a pending admission before inspecting the active slot.
                // The harness signals an admitted run and preserves its queues.
                run_stop.cancel();
                let stopped = harness.stop_preserving_queue();
                run_cancel.cancel();
                stopped
                    .map(|_| serde_json::json!({"stopped": true}))
                    .map_err(|error| error.to_string())
            }
            "abort" => {
                let paged = msg["reclaimDrafts"] == true;
                if paged && reclaimed.available().is_err() {
                    Err("read and release the previous recalled drafts first".into())
                } else {
                    if run_active.load(std::sync::atomic::Ordering::Acquire) {
                        if paged {
                            // The RPC reader owns reclamation for paged replies.
                            // Fence admission first so the run task drives cleanup
                            // without competing for the queue or writing its images.
                            run_stop.cancel();
                        }
                        run_cancel.cancel();
                    }
                    let result = lane.abort().await;
                    external_tools.abort();
                    if paged {
                        match result {
                            Ok(result) => Ok(serde_json::json!({"aborted":true,
                                "reclaimedDrafts":reclaimed.store(result.steer.into_iter().chain(result.follow_up))})),
                            Err(rpi_harness::result::HarnessError::NoActiveRun { .. }) => {
                                Ok(serde_json::json!({"aborted":true,"reclaimedDrafts":null}))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    } else {
                        abort_result_reply(result)
                    }
                }
            }
            "configure_external_tools" => {
                rpc_configure_external_tools(
                    &lane,
                    harness,
                    run_active.load(std::sync::atomic::Ordering::Acquire),
                    &external_tools,
                    extension_session.as_ref(),
                    &mut external_names,
                    &msg,
                )
                .await
            }
            "external_tool_response" => external_tools
                .respond(&msg)
                .map(|accepted| serde_json::json!({"accepted": accepted})),
            "configure_file_io" => {
                rpc_configure_file_io(
                    &lane,
                    run_active.load(std::sync::atomic::Ordering::Acquire),
                    file_io_router.as_ref(),
                    &mut owner.file_io,
                    &stdout,
                    &msg,
                )
                .await
            }
            // Replies are never run-gated; the tool is waiting on this reader.
            "file_io_response" => {
                // Correlation belongs to the dispatcher, not the strict broker
                // envelope. Move the owned frame and strip ONLY id: arbitrary
                // extra fields must still fail the broker's exact-shape check.
                let mut reply = msg;
                if let Some(object) = reply.as_object_mut() {
                    object.remove("id");
                }
                Ok(serde_json::json!({"accepted": owner.file_io.as_ref()
                    .is_some_and(|client| client.resolve_response(&reply))}))
            }
            "get_live_tool_access" | "set_live_tool_access" if live_review => {
                crate::rpc::live_access::command(
                    reload.as_ref(),
                    harness,
                    &ready["resourceState"],
                    &msg,
                    run_active.load(std::sync::atomic::Ordering::Acquire),
                )
            }
            "get_resource_state" => {
                if msg.as_object().is_none_or(|o| {
                    o.keys()
                        .any(|k| !["type", "id", "version"].contains(&k.as_str()))
                }) || msg.get("version").is_some_and(|v| v.as_u64() != Some(1))
                {
                    Err("unsupported resource state request/schema (version 1 only)".into())
                } else {
                    crate::resource_selection::get_resource_state(harness).await
                }
            }
            "get_context_files" => crate::rpc::context_files::context_files(harness).await,
            "get_context_inventory" => {
                let allow_skill_completion = msg["group"] != "skills"
                    || msg["forCompletion"] != true
                    || *skill_completion.get_or_init(|| {
                        let global = crate::settings::load_settings_at(home.explicit_path())
                            .unwrap_or_default();
                        let project = reload
                            .as_ref()
                            .filter(|context| context.project_trusted)
                            .map(|context| crate::settings::load_project_settings(&context.cwd))
                            .unwrap_or_default();
                        crate::settings::skill_commands_enabled(&global, &project)
                    });
                crate::rpc::context_inventory::page(harness, &msg, allow_skill_completion).await
            }
            "reload_resources" => {
                if let Some(context) = &reload {
                    if run_active.load(std::sync::atomic::Ordering::Acquire)
                        || command_tasks.iter().any(|task| !task.is_finished())
                        || lane
                            .snapshot()
                            .await
                            .map_or(true, |state| state.active.is_some())
                    {
                        Err("wait for active operations before reloading resources".into())
                    } else {
                        reload_pending = false;
                        reload_rx.borrow_and_update();
                        let outcome = rpc_reload_resources(
                            harness, context,
                            (controller_selected_tools || !external_names.is_empty()).then_some(external_names.as_slice()),
                            &mut oauth_snapshot, &mut model_catalog,
                        ).await;
                        if let Some(ui) = &extension_ui {
                            ui.reload_finished();
                        }
                        Ok(serde_json::json!({"summary":outcome.summary,
                            "details":outcome.details,"hadWarnings":outcome.had_warnings,
                            "hadErrors":outcome.had_errors}))
                    }
                } else {
                    Err("resource reload is unavailable for this RPC session".into())
                }
            }
            "get_state" => {
                let mut state = rpc_get_state(&lane, harness).await;
                state["queue"]["draftRecovery"] = serde_json::json!(1);
                if shell_context.is_some() {
                    state["userShellId"] = serde_json::json!(user_shell
                        .as_ref()
                        .filter(|shell| shell.is_active())
                        .map(|shell| shell.id()));
                }
                Ok(state)
            }
            "get_session_display" => rpi_harness::session::SessionValues::load(harness.session())
                .await
                .map(|values| serde_json::json!({
                    "hideThinking": values.get_as::<bool>("display.hide_thinking"),
                    "toolOutputsExpanded": values.get_as::<bool>("display.tool_outputs_expanded"),
                }))
                .map_err(|error| error.to_string()),
            "set_session_display" => {
                let key = match msg["preference"].as_str() {
                    Some("hideThinking") => Some("display.hide_thinking"),
                    Some("toolOutputsExpanded") => Some("display.tool_outputs_expanded"),
                    _ => None,
                };
                match key {
                    Some(key) => rpi_harness::session::SessionValueWriter::new(harness.session().clone())
                        .set(key, msg["enabled"].clone())
                        .await
                        .map(|_| serde_json::json!({"enabled": msg["enabled"]}))
                        .map_err(|error| error.to_string()),
                    None => Err("Unknown session display preference".into()),
                }
            }
            "configure_extension_ui" => extension_ui
                .as_ref()
                .map(|ui| {
                    let current = extension_session.as_ref().and_then(|cell|cell.lock().ok()?.snapshot_arc());
                    ui.configure(&msg, current.as_ref(), shell_context.is_some())
                })
                .ok_or_else(|| "extension UI is unavailable for this session".into()),
            "complete_editor" | "extension_key" | "extension_prompt" | "extension_document_frame" | "read_extension_panels" | "render_markdown" => match (&extension_ui, shell_context) {
                (Some(ui), Some(context)) => ui.input(&kind, &msg, context),
                _ => Err("extension UI is unavailable for this session".into()),
            },
            "side_question_action" if shell_context.is_some() && extension_ui.as_ref().is_some_and(|ui|ui.workspace_enabled()) => {
                let host = shell_context.and_then(|ctx|ctx.action_bridge.lock().ok()?.as_ref().filter(|bridge|bridge.is_active()).map(|bridge|bridge.clone_host()));
                match (host, msg["owner"].as_u64(), msg["threadId"].as_str(), msg["op"].as_str()) {
                    (Some(host),Some(owner),Some(thread),Some(op @ ("start" | "hide" | "cancel"))) => {
                        let question = msg["question"].as_str().unwrap_or_default();
                        if thread.len() > 256 || question.len() > 65536 { Err("side question exceeds size limit".into()) }
                        else {host.side_question_ui(owner, thread.to_owned(), serde_json::json!({"op":op,"question":question})).await}
                    }
                    _ => Err("invalid or stale side question".into()),
                }
            }
            "publish_editor_draft" => extension_ui
                .as_ref()
                .ok_or_else(|| "extension UI is unavailable for this session".to_owned())
                .and_then(|ui| ui.draft(&msg)),
            "get_http_idle_timeout" | "set_http_idle_timeout" if harness.has_exact_resources() => {
                Err("HTTP idle timeout is managed by the resource profile owner".into())
            }
            "get_http_idle_timeout" => home
                .settings()
                .map(|settings| serde_json::json!({"millis":settings.http_idle_timeout_ms()}))
                .map_err(|error| error.to_string()),
            "set_http_idle_timeout" => match msg["millis"]
                .as_u64()
                .filter(|value| *value <= i64::MAX as u64)
            {
                Some(millis) => home
                    .save_default_fields(&[("httpIdleTimeout", serde_json::json!(millis))])
                    .map(|()| serde_json::json!({"millis":millis,"requiresRestart":true})),
                None => Err("an HTTP idle timeout in milliseconds is required".into()),
            },
            "get_changelog" => crate::changelog::rpc_page(&msg),
            "set_session_name" => rpc_set_session_name(harness, &msg).await,
            "get_reclaimed_draft" => reclaimed.read(&msg),
            "release_reclaimed_drafts" => reclaimed.release(&msg),
            "list_package_commands" => Ok(package_commands.list()),
            "get_available_skills" => rpc_get_available_skills(harness).await,
            "get_commands" => {
                let current = extension_session.as_ref().and_then(|cell| cell.lock().ok()?.snapshot_arc());
                let mut data = rpc_get_commands(current.as_deref().or(oauth_snapshot.as_deref()));
                // A local frontend must not forward a withdrawn slash command
                // to the model even if it never saw the original catalog.
                if let (Some(context),Some(name))=(reload.as_ref(),msg["checkCommand"].as_str()) {
                    data["wasLiveCommand"]=serde_json::json!(context.tool_context.was_live_command(name));
                }
                if msg["includeBuiltins"] == true {
                    data["builtins"] = serde_json::json!(crate::interactive_tui::build_builtin_commands_for_abi(native_durable)
                        .into_iter().map(|(name, description)| serde_json::json!({"name":name,"description":description})).collect::<Vec<_>>());
                }
                if native_durable {
                    data["commands"].as_array_mut().expect("command array").push(serde_json::json!({
                        "name":"durable", "description":crate::native_durable::COMMAND_DESCRIPTION
                    }));
                }
                Ok(data)
            }
            "get_display_history" if shell_context.is_some() => crate::rpc::message_queries::display_page(harness, &msg, shell_context.map(|ctx|&ctx.extension_session), None).await,
            "get_tool_program_branch" => {
                crate::rpc::tool_program_queries::branch(harness, &msg).await
            }
            "get_message_summaries" => crate::rpc::message_queries::summaries(harness, &msg).await,
            "get_message_window" => crate::rpc::message_queries::window(harness, &msg).await,
            "get_tool_program_children" => {
                crate::rpc::tool_program_queries::children(harness, &msg).await
            }
            "get_tool_program_child_phases" => {
                crate::rpc::tool_program_queries::phases(harness, &msg).await
            }
            "get_tool_program_child_body" => {
                crate::rpc::tool_program_queries::body(harness, &msg).await
            }
            "get_history" => rpc_get_history(&lane, harness, &msg).await,
            "get_session_tree" => crate::rpc::session_tree::page(harness, &msg).await,
            "start_session_export" => {
                crate::rpc::session_export::SessionExport::prepare(harness, &msg)
                    .await
                    .map(|export| exports.start(export))
            }
            "read_session_export" => exports.read(&msg),
            "release_session_export" => exports.release(&msg),
            "get_session_branch" => rpc_get_session_branch(harness, &msg).await,
            "append_entry" => rpc_append_entry(harness, &msg).await,
            "get_stats" => rpc_get_stats(&lane, harness).await,
            "get_branch_overview" => rpc_get_branch_overview(&lane).await,
            "get_queue" => rpc_get_queue(&lane, harness, &msg).await,
            "queue_message" => rpc_queue_message(&lane, &msg).await,
            "cancel_queued" => rpc_cancel_queued(&lane, &msg).await,
            "clear_queue" => {
                let recovery = (msg["reclaimDrafts"] == true).then_some(&mut reclaimed);
                rpc_clear_queue(&lane, recovery).await
            }
            "navigate" if run_active.load(std::sync::atomic::Ordering::Acquire) => {
                Err("cannot navigate while a run or prompt validation is active".into())
            }
            "navigate" => {
                let result = rpc_navigate(&lane, &msg, extension_session.as_ref()).await;
                if result
                    .as_ref()
                    .is_ok_and(|reply| reply["outcome"] == "completed")
                {
                    reset_cache.store(true, std::sync::atomic::Ordering::Release);
                }
                result
            }
            "get_available_models" => Ok(rpc_get_available_models(&model_catalog)),
            "get_auth_status" => Ok(rpc_get_auth_status(
                &model_catalog,
                oauth_snapshot.as_ref(),
                &home,
            )),
            "get_provider_models" => rpc_get_provider_models(&msg).await,
            "test_provider_config" => rpc_test_provider_config(&msg).await,
            "oauth" => rpc_oauth(&oauth_snapshot, &msg, &home),
            "set_api_key" => rpc_set_api_key(&msg, &home).await,
            "logout_provider" => rpc_logout_provider(&oauth_snapshot, &msg, &home),
            "set_provider_config" => rpc_set_provider_config(&msg, &home),
            "update_provider_config" => rpc_update_provider_config(&msg, &home),
            "delete_provider_config" => rpc_delete_provider_config(&msg, &home),
            "set_model" if run_active.load(std::sync::atomic::Ordering::Acquire) => {
                Err("cannot set model while a run or prompt validation is active".into())
            }
            "set_model" => rpc_set_model(&lane, &model_catalog, &msg).await,
            "set_model_defaults" if harness.has_exact_resources() => {
                Err("defaults are managed by the owner of this resource profile".into())
            }
            "set_model_defaults" if run_active.load(std::sync::atomic::Ordering::Acquire) => {
                Err("wait for the current run before changing model defaults".into())
            }
            "set_model_defaults" => {
                rpc_set_model_defaults(&lane, &model_catalog, &msg, &home).await
            }
            "get_available_thinking_levels" => Ok(rpc_get_available_thinking_levels(&lane).await),
            "set_thinking_level" => rpc_set_thinking_level(&lane, &msg).await,
            "get_available_tools" => rpc_get_available_tools(harness, &msg),
            "set_active_tools" => {
                let result = rpc_set_active_tools(harness, &msg);
                controller_selected_tools |= result.is_ok();
                result
            }
            "set_compaction_settings" if harness.has_exact_resources() => {
                Err("compaction settings are managed by the owner of this resource profile".into())
            }
            "set_compaction_settings" if run_active.load(std::sync::atomic::Ordering::Acquire) => {
                Err("cannot change compaction settings while a run or prompt validation is active".into())
            }
            "set_compaction_settings" => {
                rpc_set_compaction_settings(harness, &home, &msg)
            }
            "get_compaction_settings" => {
                let base = harness.base_compaction_settings();
                let effective = harness.compaction_settings();
                Ok(serde_json::json!({
                    "enabled": base.enabled,
                    "reserveTokens": base.reserve_tokens,
                    "keepRecentTokens": base.keep_recent_tokens,
                    "effectiveEnabled": effective.enabled,
                    "effectiveReserveTokens": effective.reserve_tokens,
                    "effectiveKeepRecentTokens": effective.keep_recent_tokens,
                }))
            }
            "ping" => Ok(serde_json::json!({"pong": true})),
            other => Err(format!("unknown command type: {other}")),
        };

        drop(model_selection);
        let response = rpc_protocol::response(Some(id.clone()), &kind, result.map(Some));
        write_line(&stdout, &response).await;
    }

    // Plain stdio drains an accepted prompt after EOF. Controller-owned
    // stdio and a disconnected Host session instead cancel that run.
    // Release approvals and await settlement before tearing down the session.
    drop(session_tools);
    ui_dialog.detach();
    drop(reload_mailbox);
    if let Some(shell) = user_shell.take() {
        shell.shutdown().await;
    }
    if cancel_on_exit && !(native_durable && native_shutdown_reconciled) {
        run_cancel.cancel();
        abort_for_rpc_shutdown(&lane, native_durable).await;
    }
    // EOF makes future external replies impossible. Disable the backend before
    // joining, without cancelling an otherwise healthy model-only run.
    external_tools.shutdown();
    if let Some(client) = owner.file_io.take() {
        client.close();
    }
    for task in command_tasks {
        let _ = task.await;
    }
    // A broken transport during healthy EOF waiting must still cancel the run.
    if let Some(mut task) = run_task {
        let result = tokio::select! {
            biased;
            result = &mut task => result,
            _ = writer_failed.cancelled() => {
                run_cancel.cancel();
                abort_for_rpc_shutdown(&lane, native_durable).await;
                external_tools.shutdown();
                task.await
            }
        };
        if let Err(error) = result {
            eprintln!("[rpi] rpc prompt task failed: {error}");
            exit_code = 1;
        }
    }
    // Ingress has ended and retained command/run producers have joined. Only
    // now can a native gate barrier cover their accepted control work before
    // commit pumps are retired. This is not the root-future Drop cleanup path.
    if native_durable && crate::native_durable::drain(harness).await.is_err() {
        eprintln!("[rpi] native durable settlement barrier failed");
        exit_code = 1;
    }
    pump_stop.cancel();
    harness.session().set_entry_commit_publisher(None);
    // Accepted writers have finished. Close the last local sender and let the
    // receiver forward queued commits before the output writer is flushed.
    drop(commit_tx);
    if let Err(error) = commit_task.await {
        eprintln!("[rpi] rpc commit event task failed: {error}");
        exit_code = 1;
    }
    let _ = dialog_task.await;
    drop(execution_observation);
    drop(execution_observer);
    let _ = event_task.await;
    // All producers have joined; close the queue and flush every queued line.
    drop(stdout);
    match writer_task.await {
        Ok(Ok(())) => {}
        error => {
            eprintln!("[rpi] rpc output failed: {error:?}");
            exit_code = 1;
        }
    }
    owner.armed = false;
    exit_code
}

// Clear before draining RPC work on normal shutdown, and on future drop.
struct RpcReloadMailbox(rpi_extensions::ReloadMailbox);

impl Drop for RpcReloadMailbox {
    fn drop(&mut self) {
        self.0.clear();
    }
}

async fn rpc_reload_resources(
    harness: &AgentHarness,
    context: &crate::session::ReloadContext,
    controller_tools: Option<&[String]>,
    oauth_snapshot: &mut Option<Arc<rpi_extensions::RegistrySnapshot>>,
    model_catalog: &mut Vec<rpi_ai::Model>,
) -> crate::session::ReloadOutcome {
    // The old snapshot can hold DLL residency through retirement.
    drop(oauth_snapshot.take());
    let outcome = if let Some(tools) = controller_tools {
        crate::session::reload_extension_resources_preserving(harness, context, tools).await
    } else {
        crate::session::reload_extension_resources(harness, context).await
    };
    *oauth_snapshot = context.extension_session.lock().unwrap().snapshot_arc();
    if !outcome.had_errors {
        *model_catalog = context
            .catalog
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
    }
    outcome
}

// All dispatcher-created tasks have a retained join, including writer/pumps
// and extension commands. Root cancellation transfers ownership to cleanup;
// never abort a future which may be joining spawn_blocking work. Cleanup needs
// the Tokio runtime to remain alive; an OS write already in progress and plugin
// callbacks cannot be forcibly preempted safely.
type OwnedRpcRun = RetainedRpcTask<()>;
struct RetainedRpcTask<T: Send + 'static> {
    task: Option<tokio::task::JoinHandle<T>>,
    cancel: tokio_util::sync::CancellationToken,
}
impl<T: Send + 'static> RetainedRpcTask<T> {
    fn new(task: tokio::task::JoinHandle<T>, cancel: tokio_util::sync::CancellationToken) -> Self {
        Self {
            task: Some(task),
            cancel,
        }
    }
    fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|task| task.is_finished())
    }
}
impl<T: Send + 'static> std::future::Future for RetainedRpcTask<T> {
    type Output = Result<T, tokio::task::JoinError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let result = std::future::Future::poll(
            std::pin::Pin::new(self.task.as_mut().expect("RPC task already joined")),
            cx,
        );
        if result.is_ready() {
            self.task.take();
        }
        result
    }
}
impl<T: Send + 'static> Drop for RetainedRpcTask<T> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            // Pruning a completed command must not cancel a healthy transport.
            if !task.is_finished() {
                self.cancel.cancel();
            }
            tokio::spawn(async move {
                if let Err(error) = task.await {
                    eprintln!("[rpi] cancelled RPC task cleanup failed: {error}");
                }
            });
        }
    }
}

// Synchronous cleanup survives cancellation/drop of the RPC owner future.
// The run is signalled before retiring waiters, preserving aborted settlement.
struct RpcOwner<'a> {
    harness: &'a AgentHarness,
    file_io: Option<crate::rpc::file_io::FileIOClient>,
    backend: Arc<crate::rpc::external_tools::ExternalTools>,
    run_cancel: tokio_util::sync::CancellationToken,
    pump_stop: tokio_util::sync::CancellationToken,
    failed: tokio_util::sync::CancellationToken,
    mailbox: rpi_extensions::UiDialogMailbox,
    armed: bool,
}
impl Drop for RpcOwner<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.run_cancel.cancel();
            if let Some(client) = self.file_io.take() {
                client.close();
            }
            self.backend.shutdown();
            self.failed.cancel();
            self.pump_stop.cancel();
            self.mailbox.detach();
            self.harness.session().set_entry_commit_publisher(None);
        }
    }
}

pub(crate) async fn rpc_get_available_skills(
    harness: &AgentHarness,
) -> Result<serde_json::Value, String> {
    let resources = harness
        .get_resources()
        .await
        .map_err(|error| error.to_string())?;
    let skills: Vec<_> = resources
        .skills
        .unwrap_or_default()
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    let data = serde_json::json!({"skills": skills});
    if serde_json::to_vec(&data)
        .map_err(|error| error.to_string())?
        .len()
        > 64 * 1024
    {
        return Err("session skill names exceed 64 KiB".into());
    }
    Ok(data)
}

pub(crate) fn rpc_get_commands(
    snapshot: Option<&rpi_extensions::RegistrySnapshot>,
) -> serde_json::Value {
    let mut commands: Vec<_> = snapshot
        .into_iter()
        .flat_map(|s| s.commands())
        .map(|command| serde_json::json!({"name":command.name,"description":command.description}))
        .collect();
    if let Some(snapshot) = snapshot {
        commands.extend(snapshot.live_commands().into_iter().map(|c|serde_json::json!({
            "name":c.name(),"description":c.description(),"liveCommandId":c.id(),"arguments":c.arguments()
        })));
    }
    serde_json::json!({"commands":commands})
}

fn invoke_live_command(
    command: &rpi_extensions::LiveCommand,
    request: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    if request
        .get("liveCommandId")
        .is_some_and(|expected| expected != &command.id())
    {
        return Err("live command expired".into());
    }
    let args = match request.get("args") {
        None => "",
        Some(value) => value.as_str().ok_or("args must be a string")?,
    };
    command.invoke(args)
}

// Only Unix Host areas resolve commands through this synchronous entry.
#[cfg(unix)]
pub(crate) fn rpc_execute_command(
    snapshot: Option<&rpi_extensions::RegistrySnapshot>,
    request: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    if let Some(command) = snapshot.and_then(|s| s.live_command(request["command"].as_str()?)) {
        return invoke_live_command(&command, request);
    }
    rpc_execute_static_command(snapshot, request)
}

fn rpc_execute_static_command(
    snapshot: Option<&rpi_extensions::RegistrySnapshot>,
    request: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    if request.get("liveCommandId").is_some() {
        return Err("live command expired".into());
    }
    let name = request
        .get("command")
        .and_then(|v| v.as_str())
        .filter(|name| !name.trim_start_matches('/').is_empty())
        .ok_or("command must be a non-empty string")?;
    let args = match request.get("args") {
        None => "",
        Some(value) => value.as_str().ok_or("args must be a string")?,
    };
    let command = snapshot
        .into_iter()
        .flat_map(|s| s.commands())
        .find(|c| c.name.trim_start_matches('/') == name.trim_start_matches('/'))
        .ok_or_else(|| format!("unknown command: {name}"))?;
    let input = serde_json::json!({"command": name, "args": args}).to_string();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = (command.handler)(
            rpi_plugin_sdk::StbStringRef::from_str(&input),
            &mut out,
            command.user_data,
        );
        // SAFETY: the callback transfers its output using the host allocator,
        // matching the TUI command invocation contract.
        let out = unsafe {
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(
                out,
                Some(rpi_extensions::host_free_string),
            )
        };
        if rc != 0 {
            return Err(format!("command failed: {name} (code {rc})"));
        }
        serde_json::from_str(&out.to_string_lossy())
            .map_err(|_| format!("command returned invalid JSON: {name}"))
    }))
    .unwrap_or_else(|_| Err(format!("command panicked: {name}")))
}

#[cfg(test)]
async fn drain_rpc_events(
    out: &RpcWriter,
    events: &mut tokio::sync::broadcast::Receiver<AgentEvent>,
) {
    loop {
        match events.try_recv() {
            Ok(event) => write_agent_event(out, &event).await,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
}

/// Admission owns and drains its blocking decoder even when cancellation wins.
/// Bounds are per prompt, and the single run slot bounds workers to one.
async fn rpc_validate_prompt(
    lane: &Arc<dyn AgentLane>,
    command: serde_json::Value,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<crate::rpc::prompt_content::ParsedPrompt, String> {
    use crate::rpc::prompt_content::parse_prompt_content;
    if cancel.is_cancelled() {
        return Err("Operation aborted during prompt validation".into());
    }
    // Capture the model before decoding. Client set_model is excluded until
    // settlement. The identity recheck below is not a model lock: extensions
    // may still mutate the harness after it, pending a harness-owned run API.
    let model = lane.get_model().await.map_err(|e| e.to_string())?;
    let mut worker = tokio::task::spawn_blocking(move || parse_prompt_content(&command));
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            // abort() cannot preempt an active spawn_blocking decoder. Await it;
            // never drop/detach its JoinHandle and never persist its result.
            let _ = worker.await;
            return Err("Operation aborted during prompt validation".into());
        }
        result = &mut worker => result.map_err(|_| "prompt validation worker failed".to_string())?,
    }?;
    if cancel.is_cancelled() {
        return Err("Operation aborted during prompt validation".into());
    }
    if result.has_images() {
        let current = lane.get_model().await.map_err(|e| e.to_string())?;
        if current.id != model.id || current.provider != model.provider || current.api != model.api
        {
            return Err("model changed during image prompt validation; retry while idle".into());
        }
        if !model.input.contains(&rpi_ai::types::InputModality::Image)
            || !current.input.contains(&rpi_ai::types::InputModality::Image)
        {
            return Err("selected model does not support image input".into());
        }
    }
    Ok(result)
}

async fn rpc_queue_prompt(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
    content: crate::rpc::prompt_content::ParsedPrompt,
    behavior: rpc_protocol::PromptStreamingBehavior,
    require_active: bool,
    continuation_entries: &mut std::collections::HashSet<String>,
) -> Result<serde_json::Value, String> {
    use rpc_protocol::PromptStreamingBehavior;
    let user = rpc_prompt_message(content);
    let queued = if require_active {
        harness
            .queue_prompt_for_active_attempt(user, behavior.queue())
            .await
    } else {
        match behavior {
            PromptStreamingBehavior::Steer => lane.steer(user).await,
            PromptStreamingBehavior::FollowUp => lane.follow_up(user).await,
        }
    }
    .map_err(|error| error.to_string())?;
    if !require_active {
        continuation_entries.insert(queued.entry_id.clone());
    }
    Ok(queued_prompt_receipt(&queued.entry_id, behavior.queue()))
}

fn rpc_prompt_message(
    content: crate::rpc::prompt_content::ParsedPrompt,
) -> rpi_agent::AgentMessage {
    use crate::rpc::prompt_content::ParsedPrompt;
    match content {
        ParsedPrompt::Legacy(text) => UserMessage::new(text, rpc_now_ms()),
        ParsedPrompt::Blocks(blocks) => {
            UserMessage::new(rpi_ai::types::UserContent::Blocks(blocks), rpc_now_ms())
        }
    }
    .into()
}

fn queued_prompt_receipt(
    entry_id: &str,
    queue: rpi_harness::session::types::QueueKind,
) -> serde_json::Value {
    serde_json::json!({"accepted": true, "disposition": "queued", "entryId": entry_id, "queue": queue.as_str()})
}

async fn rpc_configure_file_io(
    lane: &Arc<dyn AgentLane>,
    run_active: bool,
    router: Option<&Arc<rpi_tools::file_io::FileIORouter>>,
    owner: &mut Option<crate::rpc::file_io::FileIOClient>,
    writer: &RpcWriter,
    command: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    use rpi_tools::file_io::FileIOCapabilities;
    if run_active
        || lane
            .snapshot()
            .await
            .map_err(|e| e.to_string())?
            .active
            .is_some()
    {
        return Err("cannot configure file I/O while a run or prompt validation is active".into());
    }
    let read_text = command
        .get("readText")
        .and_then(serde_json::Value::as_bool)
        .ok_or("readText must be a boolean")?;
    let write_text = command
        .get("writeText")
        .and_then(serde_json::Value::as_bool)
        .ok_or("writeText must be a boolean")?;
    let router = router.ok_or("this embedded harness has no attached built-in file I/O router")?;
    // Close the old unique owner before installing a fresh weak backend. After
    // transport loss the selected router remains client-authoritative: no fallback.
    if let Some(old) = owner.take() {
        old.close();
    }
    let next =
        (read_text || write_text).then(|| crate::rpc::file_io::FileIOClient::new(writer.clone()));
    router
        .configure(
            FileIOCapabilities {
                read_text,
                write_text,
            },
            next.as_ref().map(|c| c.backend()),
        )
        .await
        .map_err(|e| e.to_string())?;
    *owner = next;
    Ok(serde_json::json!({"readText": read_text, "writeText": write_text}))
}

/// Stop an unadmitted RPC operation or keep driving an admitted one to settlement.
async fn rpc_run_cancellable<T>(
    harness: &AgentHarness,
    lane: &Arc<dyn AgentLane>,
    cancel: tokio_util::sync::CancellationToken,
    execution_request: &rpi_harness::execution::ExecutionRequest,
    operation: impl std::future::Future<Output = Result<T, String>>,
) -> Result<(T, Option<rpi_harness::agent_harness::AbortResult>), String> {
    if cancel.is_cancelled() {
        return Err("Operation aborted".into());
    }
    tokio::pin!(operation);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            if execution_request.admission_cancelled() {
                if execution_request.last_execution().is_none() {
                    return Err("Operation aborted".into());
                }
                // Stop already signalled the admitted run. Drive its cleanup
                // without calling the queue-reclaiming abort path.
                return operation.await.map(|value| (value, None));
            }
            if !harness.active_operation_snapshot().is_some_and(|run| run.lane == "main") {
                return Err("Operation aborted".into());
            }
            // Poll once here to reserve our place at the write gate before the
            // operation can settle. A synchronous provider hook can then block
            // this task on AppendEntry behind that very waiter. Drive a pending
            // abort independently, and keep driving any I/O owned by the run.
            let lane = Arc::clone(lane);
            let mut abort = Box::pin(async move { lane.abort().await });
            if let std::task::Poll::Ready(result) = futures::poll!(&mut abort) {
                return Ok((operation.await?, result.ok()));
            }
            let task = AbortOnDropHandle::new(tokio::spawn(abort));
            let (abort, result) = tokio::join!(task, &mut operation);
            let abort = abort.map_err(|error| format!("RPC abort task failed: {error}"))?;
            Ok((result?, abort.ok()))
        }
        result = &mut operation => result.map(|value| (value, None)),
    }
}

async fn rpc_prompt_cancellable(
    harness: &AgentHarness,
    lane: &Arc<dyn AgentLane>,
    content: crate::rpc::prompt_content::ParsedPrompt,
    cancel: tokio_util::sync::CancellationToken,
    execution_request: &rpi_harness::execution::ExecutionRequest,
) -> Result<serde_json::Value, String> {
    let (mut value, reclaimed) = rpc_run_cancellable(
        harness,
        lane,
        cancel,
        execution_request,
        rpc_prompt_content(lane, content),
    )
    .await?;
    // Return the atomically reclaimed queue so the client can restore it.
    if let (Some(reclaimed), Some(object)) = (reclaimed, value.as_object_mut()) {
        object.insert("reclaimed".to_string(), reclaimed_payload(&reclaimed));
    }
    Ok(value)
}

/// Reclaimed queue entries from an abort, for replies that also settle a run.
fn reclaimed_payload(result: &rpi_harness::agent_harness::AbortResult) -> serde_json::Value {
    serde_json::json!({
        "steer": crate::extensions_actions::queued_message_payloads(&result.steer),
        "followUp": crate::extensions_actions::queued_message_payloads(&result.follow_up),
    })
}

/// Compact the branch, unless the caller cancels first.
///
/// Compaction is its own operation kind in the harness: it spends a provider
/// call on the summary, so it takes the same single-run slot and reports the
/// same settlement shape a prompt does.
async fn rpc_compact_cancellable(
    harness: &AgentHarness,
    lane: &Arc<dyn AgentLane>,
    instructions: Option<String>,
    cancel: tokio_util::sync::CancellationToken,
    execution_request: &rpi_harness::execution::ExecutionRequest,
) -> Result<serde_json::Value, String> {
    let compact = async {
        match lane.compact(instructions.as_deref()).await {
            Ok(result) => Ok(compaction_json(&result)),
            Err(error) => Err(error.to_string()),
        }
    };
    rpc_run_cancellable(harness, lane, cancel, execution_request, compact)
        .await
        .map(|(value, _)| value)
}

/// Reduce a compaction result to what a client needs: the verdict, and a line
/// a transcript can print.
pub(crate) fn compaction_json(result: &CompactionResult) -> serde_json::Value {
    let mut value = match &result.outcome {
        CompactionOutcome::Completed { leaf_id, entry } => {
            let (tokens_before, retained) = match entry {
                rpi_harness::session::types::Entry::Compaction(compaction) => {
                    (compaction.tokens_before, compaction.retained_tail.len())
                }
                _ => (0, 0),
            };
            serde_json::json!({
                "outcome": "compacted",
                "leafId": leaf_id,
                "tokensBefore": tokens_before,
                "retainedMessages": retained,
                "summary": format!(
                    "Conversation compacted · {} tokens before, {} messages kept.",
                    tokens_before, retained
                ),
            })
        }
        CompactionOutcome::Declined { leaf_id } => serde_json::json!({
            "outcome": "declined",
            "leafId": leaf_id,
            "summary": "Nothing to compact yet.",
        }),
        CompactionOutcome::Aborted { leaf_id } => serde_json::json!({
            "outcome": "aborted",
            "leafId": leaf_id,
            "summary": "Compaction aborted.",
        }),
        CompactionOutcome::Failed { leaf_id, error } => serde_json::json!({
            "outcome": "failed",
            "leafId": leaf_id,
            "error": error.message,
            "summary": format!("Compaction failed: {}", error.message),
        }),
    };
    value["runId"] = serde_json::json!(result.run_id);
    value
}

/// Drive the run recovery left behind, unless the caller cancels first.
///
/// `Ok(None)` from the lane means there was nothing to resume: the run is
/// reported as `skipped` so the client can settle without inventing an outcome.
async fn rpc_resume_cancellable(
    harness: &AgentHarness,
    lane: &Arc<dyn AgentLane>,
    cancel: tokio_util::sync::CancellationToken,
    execution_request: &rpi_harness::execution::ExecutionRequest,
) -> Result<serde_json::Value, String> {
    let resume = async {
        match lane.resume_pending().await {
            Ok(Some(result)) => {
                let (outcome, final_text, error) = rpc_outcome_str(&result.outcome);
                Ok(serde_json::json!({
                    "runId": result.run_id,
                    "outcome": outcome,
                    "finalText": final_text,
                    "error": error,
                    "resumed": true,
                }))
            }
            Ok(None) => Ok(serde_json::json!({"outcome": "skipped", "resumed": false})),
            Err(error) => Err(error.to_string()),
        }
    };
    rpc_run_cancellable(harness, lane, cancel, execution_request, resume)
        .await
        .map(|(value, _)| value)
}

pub(crate) fn rpc_outcome_str(
    outcome: &HarnessRunOutcome,
) -> (&'static str, Option<String>, Option<String>) {
    match outcome {
        HarnessRunOutcome::Completed { final_message, .. } => {
            ("completed", Some(assistant_text(final_message)), None)
        }
        HarnessRunOutcome::Aborted { final_message, .. } => {
            ("aborted", Some(assistant_text(final_message)), None)
        }
        // A failed run can end with nothing to say, which is exactly when the
        // reason matters: rate limits and provider errors live here.
        HarnessRunOutcome::Failed {
            final_message,
            error,
            ..
        } => (
            "failed",
            final_message.as_ref().map(assistant_text),
            Some(error.message.clone()),
        ),
        HarnessRunOutcome::Suspended { .. } => ("suspended", None, None),
    }
}

async fn rpc_prompt_content(
    lane: &Arc<dyn AgentLane>,
    content: crate::rpc::prompt_content::ParsedPrompt,
) -> Result<serde_json::Value, String> {
    use crate::rpc::prompt_content::ParsedPrompt;
    let result = match content {
        ParsedPrompt::Legacy(text) => lane.prompt_text(&text, Vec::new()).await,
        ParsedPrompt::Blocks(blocks) => {
            lane.prompt_message(rpi_agent::AgentMessage::User(UserMessage::new(
                rpi_ai::types::UserContent::Blocks(blocks),
                rpc_now_ms(),
            )))
            .await
        }
    }
    .map_err(|e| e.to_string())?;
    Ok(prompt_run_json(result))
}

fn prompt_run_json(result: rpi_harness::agent_harness::RunResult) -> serde_json::Value {
    let (outcome, final_text, error) = rpc_outcome_str(&result.outcome);
    serde_json::json!({"runId":result.run_id, "outcome": outcome, "finalText": final_text, "error": error})
}

pub(crate) async fn rpc_set_session_name(
    harness: &AgentHarness,
    request: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let name = request["name"].as_str().unwrap_or_default().trim();
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err("name must contain 1-120 non-control characters".into());
    }
    harness
        .set_name(Some(name))
        .await
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({"sessionName":name}))
}

pub(crate) async fn rpc_get_state(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
) -> serde_json::Value {
    let model = lane.get_model().await.ok();
    let thinking = lane
        .get_thinking_level()
        .await
        .ok()
        .map(|t| serde_json::to_value(t).unwrap_or(serde_json::Value::Null));
    let active_tools = if harness.has_exact_resources() {
        harness
            .execution_context()
            .ok()
            .and_then(|v| v.get("tools").cloned())
            .unwrap_or_else(|| serde_json::json!([]))
    } else {
        serde_json::json!(lane.get_active_tools().await.unwrap_or_default())
    };
    let leaf_id = lane.get_leaf_id().await.ok().flatten();
    let context = rpc_context_usage(lane, harness).await;
    let active_operation = lane.active_operation().await.ok().flatten().map(|active| {
        serde_json::json!({
            "runId": active.run_id,
            "lane": active.lane,
            "kind": format!("{:?}", active.kind).to_lowercase(),
        })
    });
    let queued = lane.queued_messages().await.unwrap_or_default();
    let stats = rpc_get_stats(lane, harness).await.ok();
    serde_json::json!({
        "modelId": model.as_ref().map(|model| model.id.clone()),
        "model": model.as_ref().map(|model| model.id.clone()),
        "provider": model.as_ref().map(|model| model.provider.clone()),
        "thinkingLevel": thinking,
        "activeTools": active_tools,
        "leafId": leaf_id,
        "context": context,
        "sessionId": harness.session().storage().metadata().id,
        "sessionName": harness.get_name().await.ok().flatten(),
        "rpiVersion": crate::VERSION,
        "activeOperation": active_operation,
        "queue": {
            // Text-only view: these consumers render a single-line pending row.
            // Attachments travel in the `Abort` / `ClearQueue` replies, which
            // keep the per-message pairing.
            //
            // Each queue is serialized on its own. `texts()` chains steering and
            // follow-up, so using it here would put follow-up texts in the
            // `steering` field and duplicate them in `followUp`.
            "steering": queued
                .steering
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            "followUp": queued.follow_up.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            "steeringCount": queued.steering.len(),
            "followUpCount": queued.follow_up.len(),
        },
        "stats": stats,
    })
}

pub(crate) fn rpc_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn rpc_message_text(value: &serde_json::Value) -> String {
    let Some(content) = value.get("content") else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block.get("text").and_then(|text| text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) async fn rpc_get_history(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let limit = msg
        .get("limit")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let after_seq = msg.get("afterSeq").and_then(serde_json::Value::as_u64);
    let before_seq = msg.get("beforeSeq").and_then(serde_json::Value::as_u64);
    let page = harness
        .session()
        .record_page(&rpi_harness::session::types::RecordPageQuery {
            lane: lane.name().to_owned(),
            after_seq,
            before_seq,
            limit,
            from_end: before_seq.is_some() || after_seq.is_none(),
        })
        .await
        .map_err(|error| error.to_string())?;
    let records = page.records;
    let total = page.total;
    let has_more = total > records.len();
    let first_seq = records.first().map(LaneRecord::seq);
    let last_seq = records.last().map(LaneRecord::seq);
    let open_operations = harness
        .session()
        .find_open_operations(lane.name(), Some(50))
        .await
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "records": records.iter().map(|record| serde_json::to_value(record).unwrap_or(serde_json::Value::Null)).collect::<Vec<_>>(),
        "total": total,
        "limit": limit,
        "afterSeq": after_seq,
        "beforeSeq": before_seq,
        "firstSeq": first_seq,
        "lastSeq": last_seq,
        "hasMore": has_more,
        "leafId": lane.get_leaf_id().await.ok().flatten(),
        "openOperations": open_operations.iter().map(|record| serde_json::to_value(record).unwrap_or(serde_json::Value::Null)).collect::<Vec<_>>(),
    }))
}

async fn rpc_get_session_branch(
    harness: &AgentHarness,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Envelope fields are not query arguments. Everything else is validated by
    // the same strict parser used by the runtime action.
    let mut args = msg.clone();
    if let Some(args) = args.as_object_mut() {
        args.remove("type");
        args.remove("id");
    }
    let request = branch_entry_query(&args)?;
    let (entries, session_id, leaf_id) = branch_snapshot(harness, &request).await?;
    let entries = entries
        .iter()
        .map(|entry| serde_json::to_value(entry).map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({
        "entries": entries,
        "count": entries.len(),
        "filtered": true,
        "sessionId": session_id,
        "leafId": leaf_id,
        "scopedAppend": true,
    }))
}

async fn rpc_append_entry(
    harness: &AgentHarness,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let custom_type = msg
        .get("customType")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "append_entry requires a non-empty string `customType`".to_string())?;
    crate::resource_selection::validate_public_entry(custom_type, msg.get("data"))?;
    let entry_id = if let Some(expected) = msg.get("expected") {
        let guard = serde_json::from_value(expected.clone())
            .map_err(|error| format!("invalid expected guard: {error}"))?;
        harness
            .append_scoped_entry(
                &guard,
                rpi_harness::agent_harness::ScopedEntry::Custom {
                    custom_type: custom_type.to_owned(),
                    data: msg.get("data").cloned(),
                },
            )
            .await
    } else {
        harness
            .append_custom_entry(custom_type, msg.get("data").cloned())
            .await
    }
    .map_err(|error| error.to_string())?;
    let mut response = serde_json::json!({"entryId": entry_id, "customType": custom_type});
    if msg.get("expected").is_some() {
        response["scoped"] = serde_json::json!(true);
    }
    Ok(response)
}

pub(crate) async fn rpc_get_branch_overview(
    lane: &Arc<dyn AgentLane>,
) -> Result<serde_json::Value, String> {
    let overview = lane
        .session_view()
        .branch_overview()
        .await
        .map_err(|error| error.to_string())?;
    serde_json::to_value(overview).map_err(|error| error.to_string())
}

async fn rpc_get_stats(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
) -> Result<serde_json::Value, String> {
    let stats = lane.get_stats().await.map_err(|error| error.to_string())?;
    let operation_counts = harness
        .session()
        .operation_counts(lane.name())
        .await
        .map_err(|error| error.to_string())?;
    let count = |name: &str| operation_counts.get(name).copied().unwrap_or_default();
    let model = lane.get_model().await.ok();
    let input = stats.cached_tokens + stats.uncached_tokens;
    Ok(serde_json::json!({
        "messageCount": stats.message_count,
        "operationCount": count("operation_finished"),
        "retryCount": count("retry_pending"),
        "compactionCount": count("compaction"),
        "resumeCount": count("resume"),
        "operationCounts": operation_counts,
        "provider": model.as_ref().map(|value| value.provider.clone()),
        "modelId": model.as_ref().map(|value| value.id.clone()),
        "cachedTokens": stats.cached_tokens,
        "uncachedTokens": stats.uncached_tokens,
        "totalTokens": stats.total_tokens,
        "costTotal": stats.cost_total,
        "cacheHitRatio": if input > 0 { Some(stats.cached_tokens as f64 / input as f64) } else { None::<f64> },
    }))
}

async fn rpc_get_queue(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let include_completed = msg
        .get("includeCompleted")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // Filter before cloning/hydrating; legacy streaming progress is unrelated.
    let mut records = Vec::new();
    for record_type in ["queue_enqueued", "queue_cancelled"] {
        records.extend(
            harness
                .session()
                .find_records(&RecordQuery {
                    lane: Some(lane.name().to_string()),
                    record_type: Some(record_type),
                    order: Some(EntryOrder::OldestFirst),
                    ..Default::default()
                })
                .await
                .map_err(|error| error.to_string())?,
        );
    }
    records.sort_unstable_by_key(LaneRecord::seq);
    let mut cancelled = std::collections::HashMap::<String, u64>::new();
    for record in &records {
        if let LaneRecord::QueueCancelled(record) = record {
            cancelled.insert(record.entry_id.clone(), record.base.seq);
        }
    }
    let mut items = Vec::new();
    for record in records {
        let LaneRecord::QueueEnqueued(record) = record else {
            continue;
        };
        let Some(entry_id) = record.target.get("id").and_then(|value| value.as_str()) else {
            continue;
        };
        // Check attempt liveness before looking up the committed entry. Delivery
        // releases the reservation only after its entry is visible in storage.
        let expired = record
            .active_prompt_attempt
            .as_deref()
            .is_some_and(|attempt| !harness.active_prompt_attempt(attempt, entry_id));
        let (status, completed_seq) = if let Some(seq) = cancelled.get(entry_id) {
            ("cancelled", Some(*seq))
        } else if let Some(entry) = harness.get_entry(entry_id).await.ok().flatten() {
            ("consumed", Some(entry.base().seq))
        } else if expired {
            ("cancelled", None)
        } else {
            ("queued", None)
        };
        if status != "queued" && !include_completed {
            continue;
        }
        let message = record
            .target
            .get("message")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        items.push(serde_json::json!({
            "entryId": entry_id,
            "queue": record.queue,
            "status": status,
            "text": rpc_message_text(&message),
            "message": message,
            "runId": record.run_id,
            "seq": record.base.seq,
            "completedSeq": completed_seq,
        }));
    }
    Ok(
        serde_json::json!({"items": items, "count": items.len(), "includeCompleted": include_completed}),
    )
}

/// Queue names that select `next_run`.
///
/// `get_queue` reports a `NextRun` item as `"nextRun"` (from
/// `QueueKind::as_str()`), while the Web frontend's selector sends
/// `"nextTurn"`. Editing such an item cancels it and re-submits the reported
/// name, so that spelling has to round-trip back into an enqueue instead of
/// being rejected with `unknown queue kind`.
fn is_next_run_queue(queue: &str) -> bool {
    matches!(queue, "nextTurn" | "next_run" | "nextRun")
}

async fn rpc_queue_message(
    lane: &Arc<dyn AgentLane>,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let text = msg
        .get("message")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| "queue_message requires a non-empty string `message`".to_string())?;
    let message = rpi_agent::message::AgentMessage::User(UserMessage::new(text, rpc_now_ms()));
    let queue = msg
        .get("deliverAs")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("followUp");
    let result = match queue {
        "steer" => lane.steer(message).await,
        "followUp" | "follow_up" => lane.follow_up(message).await,
        queue if is_next_run_queue(queue) => lane.next_run(message).await,
        other => return Err(format!("unknown queue kind: {other}")),
    }
    .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "accepted": true,
        "entryId": result.entry_id,
        "queue": queue,
    }))
}

async fn rpc_cancel_queued(
    lane: &Arc<dyn AgentLane>,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let entry_id = msg
        .get("entryId")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "cancel_queued requires `entryId`".to_string())?;
    let result = lane
        .cancel_queued(entry_id)
        .await
        .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "entryId": entry_id,
        "outcome": format!("{:?}", result.outcome).to_lowercase(),
    }))
}

/// The `abort` reply. Reclaimed queue entries travel back as `{text, images}`
/// so a remote UI can restore them instead of losing staged input.
fn abort_response(result: &rpi_harness::agent_harness::AbortResult) -> serde_json::Value {
    serde_json::json!({
        "aborted": true,
        "steer": crate::extensions_actions::queued_message_payloads(&result.steer),
        "followUp": crate::extensions_actions::queued_message_payloads(&result.follow_up),
    })
}

/// Map a lane abort to its RPC reply.
///
/// A stop button is idempotent: an already-idle lane reports success with
/// nothing reclaimed instead of surfacing `NoActiveRun`. Any other error is
/// still reported.
fn abort_result_reply(
    result: Result<rpi_harness::agent_harness::AbortResult, rpi_harness::result::HarnessError>,
) -> Result<serde_json::Value, String> {
    match result {
        Ok(result) => Ok(abort_response(&result)),
        Err(rpi_harness::result::HarnessError::NoActiveRun { .. }) => {
            Ok(abort_response(&rpi_harness::agent_harness::AbortResult {
                run_id: String::new(),
                steer: Vec::new(),
                follow_up: Vec::new(),
            }))
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn rpc_clear_queue(
    lane: &Arc<dyn AgentLane>,
    recovery: Option<&mut crate::rpc::reclaimed_drafts::ReclaimedDrafts>,
) -> Result<serde_json::Value, String> {
    if let Some(batch) = recovery.as_deref() {
        batch.available()?;
    }
    let result = lane
        .clear_queue()
        .await
        .map_err(|error| error.to_string())?;
    if let Some(batch) = recovery {
        let cleared = result.steering.len() + result.follow_up.len();
        let messages = result
            .steering
            .into_iter()
            .chain(result.follow_up)
            .map(rpi_harness::agent_harness::QueuedMessageView::into_message);
        return Ok(serde_json::json!({"cleared":cleared,"reclaimedDrafts":batch.store(messages)}));
    }
    Ok(serde_json::json!({
        "cleared": result.steering.len() + result.follow_up.len(),
        // Independent per-queue views; `texts()` would mix the two and
        // duplicate follow-up entries into `steering`.
        "steering": result
            .steering
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        "followUp": result.follow_up.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
    }))
}

pub(crate) async fn rpc_navigate(
    lane: &Arc<dyn AgentLane>,
    msg: &serde_json::Value,
    extension_session: Option<&crate::session::ExtensionSessionCell>,
) -> Result<serde_json::Value, String> {
    let target_id = msg
        .get("targetId")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty());
    if lane
        .snapshot()
        .await
        .map_err(|error| error.to_string())?
        .active
        .is_some()
    {
        return Err("cannot navigate while an operation is active".to_string());
    }
    if let Some(session) = extension_session {
        if let Some(reason) = crate::session::dispatch_session_event_from_cell(
            session,
            rpi_plugin_sdk::EventTag::SessionBeforeTree,
        )
        .await
        {
            tracing::warn!(%reason, "extension vetoed SessionBeforeTree (advisory)");
        }
    }
    let result = lane
        .navigate_tree(target_id, false, None, None)
        .await
        .map_err(|error| error.to_string())?;
    let (outcome, leaf_id, error) = match result.outcome {
        rpi_harness::agent_harness::NavigationOutcome::Completed { new_leaf_id, .. } => {
            if let Some(session) = extension_session {
                if let Some(reason) = crate::session::dispatch_session_event_from_cell(
                    session,
                    rpi_plugin_sdk::EventTag::SessionTree,
                )
                .await
                {
                    tracing::warn!(%reason, "extension vetoed SessionTree (advisory)");
                }
            }
            ("completed", new_leaf_id, None)
        }
        rpi_harness::agent_harness::NavigationOutcome::Declined { leaf_id } => {
            ("declined", leaf_id, None)
        }
        rpi_harness::agent_harness::NavigationOutcome::Aborted { leaf_id } => {
            ("aborted", leaf_id, None)
        }
        rpi_harness::agent_harness::NavigationOutcome::Failed { leaf_id, error } => {
            ("failed", leaf_id, Some(error.message))
        }
    };
    Ok(serde_json::json!({
        "runId": result.run_id,
        "outcome": outcome,
        "leafId": leaf_id,
        "error": error,
    }))
}

/// How full the model's context is, measured the way compaction measures it.
///
/// The estimate uses the active compaction boundary and adjusts provider usage
/// for tools whose result bodies expire before the next request.
async fn rpc_context_usage(lane: &Arc<dyn AgentLane>, harness: &AgentHarness) -> serde_json::Value {
    // Preserve best-effort polling even when an indexed record cannot be read.
    let estimate = context_estimate(harness)
        .await
        .unwrap_or_else(|_| rpi_harness::compaction::estimate_context_tokens(&[]));
    let window = lane
        .get_model()
        .await
        .ok()
        .map(|model| model.context_window)
        .unwrap_or(0);
    context_usage_json(harness, estimate, window)
}

/// A plugin making a budget decision must distinguish an unavailable estimate
/// from an empty session. Only legacy stores fall back to a full projection.
pub(crate) async fn context_estimate(
    harness: &AgentHarness,
) -> Result<rpi_harness::compaction::ContextUsageEstimate, String> {
    use rpi_harness::compaction::build_session_context;
    use rpi_harness::session::types::{BranchBounds, EntryOrder, EntryQuery};
    if let Some(estimate) = harness.context_usage().await.map_err(|e| e.to_string())? {
        return Ok(estimate);
    }
    let entries = harness
        .find_entries_on_branch(
            &EntryQuery {
                order: Some(EntryOrder::OldestFirst),
                ..Default::default()
            },
            &BranchBounds::default(),
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(build_session_context(&entries).estimated_usage())
}

pub(crate) fn context_usage_json(
    harness: &AgentHarness,
    estimate: rpi_harness::compaction::ContextUsageEstimate,
    window: u64,
) -> serde_json::Value {
    let settings = harness.compaction_settings();
    let window = window as i64;
    let threshold = window - settings.reserve_tokens;
    let percent = if window > 0 {
        (estimate.tokens as f64) * 100.0 / (window as f64)
    } else {
        0.0
    };
    serde_json::json!({
        "tokens": estimate.tokens,
        "window": window,
        "threshold": threshold,
        "percent": (percent * 10.0).round() / 10.0,
        "reserveTokens": settings.reserve_tokens,
        "keepRecentTokens": settings.keep_recent_tokens,
        "compactionEnabled": settings.enabled,
        // A correction for expired bodies estimates the difference from the
        // last measured request using the local token heuristic.
        "estimated": estimate.last_usage_index.is_none()
            || estimate.tokens != estimate.usage_tokens.saturating_add(estimate.trailing_tokens),
        "trailingTokens": estimate.trailing_tokens,
    })
}

fn rpc_auth_provider_ids(
    model_catalog: &[rpi_ai::Model],
    home: &crate::config::AgentHome,
) -> std::collections::BTreeSet<String> {
    let mut providers =
        std::collections::BTreeSet::from(["anthropic".to_string(), "openai".to_string()]);
    providers.extend(model_catalog.iter().map(|model| model.provider.clone()));
    if let Ok(models) = home.models_config() {
        providers.extend(models.providers.keys().cloned());
    }
    providers
}

fn rpc_get_auth_status(
    model_catalog: &[rpi_ai::Model],
    oauth_snapshot: Option<&Arc<rpi_extensions::RegistrySnapshot>>,
    home: &crate::config::AgentHome,
) -> serde_json::Value {
    let store = home.read_auth().unwrap_or_default();
    let models = home.models_config().unwrap_or_default();
    let manifests = oauth_snapshot.map_or_else(Vec::new, |snapshot| {
        crate::provider::manifests_from_snapshot(snapshot)
    });
    let auth_states = crate::credentials::statuses(&models, &store, &manifests);
    let mut provider_ids = rpc_auth_provider_ids(model_catalog, home);
    if let Some(snapshot) = oauth_snapshot {
        provider_ids.extend(
            rpi_extensions::list_oauth_providers(snapshot)
                .into_iter()
                .map(|provider| provider.id),
        );
    }
    let providers = provider_ids
        .into_iter()
        .map(|provider| {
            let credential = store.get(&provider);
            let state = auth_states.get(&provider).cloned().unwrap_or(
                rpi_runtime::credentials::AuthState {
                    status: rpi_runtime::credentials::AuthStatus::Missing,
                    source: crate::credentials::CredentialSource::Missing,
                },
            );
            let oauth = matches!(credential, Some(crate::config::Credential::Oauth { .. }));
            let oauth_available =
                oauth_snapshot.is_some_and(|snapshot| snapshot.oauth_provider(&provider).is_some());
            serde_json::json!({
                "provider": provider,
                "ready": state.is_ready(),
                "source": state.source.as_json_str(),
                "status": state.status,
                "oauth": oauth,
                "oauthAvailable": oauth_available,
                "saved": credential.is_some(),
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({"providers": providers})
}

fn rpc_oauth(
    snapshot: &Option<Arc<rpi_extensions::RegistrySnapshot>>,
    msg: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let snapshot = snapshot
        .as_ref()
        .ok_or_else(|| "OAuth is unavailable without an extension provider".to_string())?;
    let provider = msg
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "oauth requires a provider".to_string())?;
    let action = msg
        .get("action")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| matches!(*value, "begin" | "exchange" | "refresh" | "revoke"))
        .ok_or_else(|| "oauth requires a valid action".to_string())?;
    let input = msg
        .get("input")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let raw = rpi_extensions::request_oauth(snapshot, provider, action, input)
        .map_err(|_| "OAuth provider request failed".to_string())?;
    let response = rpi_extensions::OAuthActionResponse::parse(raw)
        .map_err(|_| "OAuth provider returned an invalid response".to_string())?;
    match response.kind {
        rpi_extensions::OAuthResponseKind::Credential => {
            let credential = response
                .credential()
                .map_err(|_| "OAuth provider returned an invalid credential".to_string())?
                .ok_or_else(|| "OAuth provider returned no credential".to_string())?;
            home.upsert_oauth_token(
                provider,
                credential.access,
                credential.refresh,
                credential.expires_at,
            )
            .map_err(|_| "OAuth credentials could not be saved".to_string())?;
            Ok(serde_json::json!({
                "provider": provider,
                "status": "authenticated"
            }))
        }
        rpi_extensions::OAuthResponseKind::Interaction => Ok(serde_json::json!({
            "provider": provider,
            "status": "interaction",
            "display": oauth_display(&response.payload)
        })),
        rpi_extensions::OAuthResponseKind::Success => Ok(serde_json::json!({
            "provider": provider,
            "status": "success"
        })),
        rpi_extensions::OAuthResponseKind::Error => {
            Err("OAuth provider rejected the request".to_string())
        }
    }
}

/// Keep provider-defined OAuth UI data deliberately narrow. In particular,
/// token-like fields never cross the RPC boundary, even if a plugin includes
/// them in an interaction payload by mistake.
fn oauth_display(payload: &serde_json::Value) -> serde_json::Value {
    let display = payload.get("display").unwrap_or(payload);
    let Some(object) = display.as_object() else {
        return serde_json::json!({});
    };
    let mut safe = serde_json::Map::new();
    for key in [
        "title",
        "url",
        "instructions",
        "user_code",
        "verification_uri",
    ] {
        if let Some(value) = object.get(key) {
            safe.insert(key.to_string(), value.clone());
        }
    }
    serde_json::Value::Object(safe)
}

async fn rpc_get_provider_models(msg: &serde_json::Value) -> Result<serde_json::Value, String> {
    let required = |name: &str| {
        msg.get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("get_provider_models requires {name}"))
    };
    let api = required("api")?;
    let base_url = required("baseUrl")?;
    let api_key = required("apiKey")?;
    let models = crate::provider_probe::get_models(api, base_url, api_key).await?;
    Ok(serde_json::json!({"models": models}))
}

async fn rpc_test_provider_config(msg: &serde_json::Value) -> Result<serde_json::Value, String> {
    let required = |name: &str| {
        msg.get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("test_provider_config requires {name}"))
    };
    let result = crate::provider_probe::test_connection(
        required("api")?,
        required("baseUrl")?,
        required("apiKey")?,
    )
    .await?;
    serde_json::to_value(result).map_err(|error| error.to_string())
}

fn provider_model_capabilities(
    msg: &serde_json::Value,
) -> Result<crate::config::ProviderModelCapabilities, String> {
    serde::Deserialize::deserialize(msg).map_err(|error: serde_json::Error| error.to_string())
}

fn rpc_set_provider_config(
    msg: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let required = |name: &str| {
        msg.get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("set_provider_config requires {name}"))
    };
    let provider = required("provider")?;
    let api = required("api")?;
    let base_url = required("baseUrl")?;
    let api_key = required("apiKey")?;
    let model_id = required("modelId")?;
    let model_name = msg.get("modelName").and_then(serde_json::Value::as_str);
    let positive_integer = |name: &str| match msg.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            .ok_or_else(|| format!("{name} must be a positive integer"))
            .map(Some),
    };
    let context_window = positive_integer("contextWindow")?;
    let max_tokens = positive_integer("maxOutputTokens")?;
    crate::config::add_provider_at(
        home.explicit_path(),
        provider,
        api,
        base_url,
        api_key,
        crate::config::ProviderModelConfig {
            id: model_id,
            name: model_name,
            context_window,
            max_tokens,
        },
        provider_model_capabilities(msg)?,
    )?;
    Ok(serde_json::json!({
        "provider": provider,
        "modelId": model_id,
        "api": api,
        "requiresRestart": true,
    }))
}

fn rpc_update_provider_config(
    msg: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let required = |name: &str| {
        msg.get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("update_provider_config requires {name}"))
    };
    let positive_integer = |name: &str| match msg.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            .ok_or_else(|| format!("{name} must be a positive integer"))
            .map(Some),
    };
    let provider = required("provider")?;
    let api = required("api")?;
    let base_url = required("baseUrl")?;
    let model_id = required("modelId")?;
    crate::config::update_provider_at(
        home.explicit_path(),
        provider,
        api,
        base_url,
        msg.get("apiKey").and_then(serde_json::Value::as_str),
        crate::config::ProviderModelConfig {
            id: model_id,
            name: msg.get("modelName").and_then(serde_json::Value::as_str),
            context_window: positive_integer("contextWindow")?,
            max_tokens: positive_integer("maxOutputTokens")?,
        },
        provider_model_capabilities(msg)?,
    )?;
    Ok(serde_json::json!({
        "provider": provider,
        "modelId": model_id,
        "requiresRestart": true,
    }))
}

fn rpc_delete_provider_config(
    msg: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let provider = msg
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "delete_provider_config requires provider".to_string())?;
    home.delete_provider(provider)?;
    Ok(serde_json::json!({
        "provider": provider,
        "requiresRestart": true,
    }))
}

fn rpc_logout_provider(
    snapshot: &Option<Arc<rpi_extensions::RegistrySnapshot>>,
    request: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let requested = request["provider"]
        .as_str()
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .ok_or("logout requires a provider")?;
    let removed = crate::auth::logout_provider(home, snapshot.as_ref(), requested)?;
    Ok(serde_json::json!({"provider":requested,"removed":removed,"requiresRestart":removed}))
}

async fn rpc_set_api_key(
    msg: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let provider = msg
        .get("provider")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "set_api_key requires a provider".to_string())?;
    let api_key = msg
        .get("apiKey")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "set_api_key requires a non-empty apiKey".to_string())?;
    home.upsert_credential(
        provider,
        crate::config::Credential::ApiKey {
            key: Some(api_key.to_string()),
            env: None,
        },
    )
    .map_err(|error| error.to_string())?;
    Ok(serde_json::json!({
        "provider": provider,
        "ready": true,
        "source": "auth.json",
        "requiresRestart": true,
    }))
}

pub(crate) fn rpc_get_available_models(catalog: &[rpi_ai::Model]) -> serde_json::Value {
    let models = catalog
        .iter()
        .map(crate::rpc::protocol::model_descriptor)
        .collect::<Vec<_>>();
    serde_json::json!({"models": models, "exactProviderMatch": true})
}

pub(crate) async fn rpc_get_available_thinking_levels(
    lane: &Arc<dyn AgentLane>,
) -> serde_json::Value {
    let levels = lane
        .get_model()
        .await
        .map(|model| model.supported_thinking_levels())
        .unwrap_or_default();
    serde_json::json!({"levels": levels})
}

async fn rpc_configure_external_tools(
    lane: &Arc<dyn AgentLane>,
    harness: &AgentHarness,
    run_active: bool,
    backend: &Arc<crate::rpc::external_tools::ExternalTools>,
    extension_session: Option<&crate::session::ExtensionSessionCell>,
    old_names: &mut Vec<String>,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    use rpi_harness::types::HarnessTool;
    use rpi_tools::tools::external::{
        create_external_tool, validate_external_tool_definitions, ExternalToolDefinition,
    };
    if run_active
        || lane
            .snapshot()
            .await
            .map_err(|e| e.to_string())?
            .active
            .is_some()
    {
        return Err("cannot configure external tools while a run is active".into());
    }
    let prompt_append = msg
        .get("appendSystemPrompt")
        .map(|value| {
            value
                .as_str()
                .filter(|text| {
                    !text.trim().is_empty()
                        && text.len() <= crate::rpc::protocol::MAX_CLIENT_PROMPT_BYTES
                })
                .map(str::to_owned)
                .ok_or("appendSystemPrompt must be a nonblank string of at most 8192 bytes")
        })
        .transpose()?;
    let definitions: Vec<ExternalToolDefinition> =
        serde_json::from_value(msg["tools"].clone()).map_err(|e| e.to_string())?;
    // Reserve security/native names even when unavailable or disabled at launch.
    // The harness checks all current registry names when it commits the delta.
    let reserved = [
        "read",
        "write",
        "edit",
        "bash",
        "powershell",
        "docs",
        "grep",
        "find",
        "ls",
        "image",
        "permissions",
        "permission",
        "ask_user",
        "plan_mode_start",
        "plan_mode_complete",
        rpi_harness::agent_harness::SEARCH_NAME,
    ]
    .iter()
    .map(|name| name.to_string())
    .collect::<Vec<_>>();
    validate_external_tool_definitions(&definitions, &reserved).map_err(|e| e.to_string())?;
    let names = definitions
        .iter()
        .map(|def| def.name.clone())
        .collect::<Vec<_>>();
    let incoming = definitions
        .into_iter()
        .map(|def| HarnessTool::new(create_external_tool(def, backend.clone())))
        .collect();
    let bridge = match extension_session {
        Some(cell) => cell
            .lock()
            .map_err(|_| "extension session unavailable")?
            .action_bridge(),
        None => None,
    };
    let active = harness
        .update_client_tools_with_reservation(old_names, incoming, prompt_append, || {
            if let Some(bridge) = bridge.as_ref() {
                bridge.set_controller_tool_names(&names)?;
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    *old_names = names.clone();
    Ok(serde_json::json!({"tools": names, "activeTools": active}))
}

fn rpc_get_available_tools(
    harness: &AgentHarness,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let registry = harness
        .tool_registry_snapshot()
        .map_err(|e| e.to_string())?;
    let catalog = (args["includeMetadata"] == true)
        .then(|| registry.catalog(args["liveOnly"] == true, args["includeSchemas"] == true));
    let editable = !registry.exact;
    let loadout = registry.loadout_names();
    let effective = &registry.effective;
    let active = if editable {
        &registry.selected
    } else {
        effective
    };
    let tools = registry
        .tools
        .iter()
        .map(|tool| tool.tool.schema().name.clone())
        .collect::<Vec<_>>();
    let mut response = serde_json::json!({
        "tools": tools,
        "activeTools": active,
        "effectiveActiveTools": effective,
        "toolRevision": registry.revision,
        "followsRegistry": registry.follows_registry,
        "selectableTools": registry.selectable_names(),
        "toolsEditable": editable,
        "loadout": loadout
    });
    if let Some(catalog) = catalog {
        response["catalog"] = catalog;
    }
    Ok(response)
}

fn rpc_model_id(msg: &serde_json::Value) -> Option<&str> {
    msg.get("modelId")
        .or_else(|| msg.get("model"))
        .and_then(serde_json::Value::as_str)
}

pub(crate) fn rpc_resolve_model<'a>(
    catalog: &'a [rpi_ai::Model],
    msg: &serde_json::Value,
) -> Result<&'a rpi_ai::Model, String> {
    let id = rpc_model_id(msg).ok_or("set_model requires `modelId`")?;
    let provider = msg.get("provider").and_then(serde_json::Value::as_str);
    // Unqualified RPC requests historically select the first matching id.
    let model = match provider {
        Some(provider) => crate::provider::qualified_model(catalog, provider, id)?,
        None => catalog
            .iter()
            .find(|model| model.id.eq_ignore_ascii_case(id)),
    };
    model.ok_or_else(|| format!("unknown model: {id}"))
}

async fn rpc_set_model(
    lane: &Arc<dyn AgentLane>,
    catalog: &[rpi_ai::Model],
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let model = rpc_resolve_model(catalog, msg)?;
    lane.set_model(model.clone())
        .await
        .map_err(|e| e.to_string())?;
    // Preserve the stdio response, including a null provider for bare ids.
    let id = rpc_model_id(msg);
    let provider = msg.get("provider").and_then(serde_json::Value::as_str);
    Ok(serde_json::json!({"modelId": id, "provider": provider}))
}

async fn rpc_set_model_defaults(
    lane: &Arc<dyn AgentLane>,
    catalog: &[rpi_ai::Model],
    request: &serde_json::Value,
    home: &crate::config::AgentHome,
) -> Result<serde_json::Value, String> {
    let fields = match (
        request["modelId"].as_str(),
        request["thinkingLevel"].is_null(),
    ) {
        (Some(_), true) => {
            rpc_set_model(lane, catalog, request).await?;
            let model = lane.get_model().await.map_err(|error| error.to_string())?;
            vec![
                ("defaultProvider", serde_json::json!(model.provider)),
                ("defaultModel", serde_json::json!(model.id)),
            ]
        }
        (None, false) => {
            let result = rpc_set_thinking_level(lane, request).await?;
            vec![("defaultThinkingLevel", result["thinkingLevel"].clone())]
        }
        _ => return Err("select one default model or one default thinking level".into()),
    };
    let result = home.save_default_fields(&fields);
    Ok(serde_json::json!({"saved":result.is_ok(),"saveError":result.err()}))
}

pub(crate) async fn rpc_set_thinking_level(
    lane: &Arc<dyn AgentLane>,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let value = msg
        .get("level")
        .or_else(|| msg.get("thinkingLevel"))
        .ok_or("set_thinking_level requires `level`")?;
    let level: rpi_ai::types::ThinkingLevel = serde_json::from_value(value.clone())
        .map_err(|_| "invalid thinking level label".to_string())?;
    lane.set_thinking_level(level)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"thinkingLevel": level}))
}

/// Update the **base** auto-compaction settings (`settings.json`
/// `compaction`) live in the harness and persist them to this session's
/// `settings.json`. `reserveTokens` is the number of tokens kept free in the
/// model context window; compaction triggers when usage exceeds
/// `window - reserveTokens`. `keepRecentTokens` is the recent tail retained
/// after a compaction summary. Per-model overrides are never modified here:
/// `enabled`, `reserveTokens` and `keepRecentTokens` describe the base, while
/// `effective*` fields describe the active model after applying its override.
pub(crate) fn rpc_set_compaction_settings(
    harness: &AgentHarness,
    home: &crate::config::AgentHome,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let enabled = msg
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .ok_or("set_compaction_settings requires `enabled` (boolean)")?;
    let reserve_tokens = msg
        .get("reserveTokens")
        .map(|value| {
            value
                .as_i64()
                .filter(|&tokens| tokens >= 0)
                .ok_or("reserveTokens must be a non-negative integer")
        })
        .transpose()?;
    let keep_recent_tokens = msg
        .get("keepRecentTokens")
        .map(|value| {
            value
                .as_i64()
                .filter(|&tokens| tokens >= 0)
                .ok_or("keepRecentTokens must be a non-negative integer")
        })
        .transpose()?;
    let mut settings = home.settings().map_err(|e| e.to_string())?;
    let base =
        settings.update_compaction_settings(home, enabled, reserve_tokens, keep_recent_tokens)?;
    harness.set_compaction_settings(base);
    let effective = harness.compaction_settings();
    Ok(serde_json::json!({
        "enabled": base.enabled,
        "reserveTokens": base.reserve_tokens,
        "keepRecentTokens": base.keep_recent_tokens,
        "effectiveEnabled": effective.enabled,
        "effectiveReserveTokens": effective.reserve_tokens,
        "effectiveKeepRecentTokens": effective.keep_recent_tokens,
    }))
}

pub(crate) fn expected_tool_revision(msg: &serde_json::Value) -> Result<Option<&str>, String> {
    msg.get("expectedToolRevision")
        .map(|v| {
            v.as_str()
                .ok_or_else(|| "expectedToolRevision must be a string".to_owned())
        })
        .transpose()
}

fn rpc_set_active_tools(
    harness: &AgentHarness,
    msg: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let tools = msg
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or("tool names must be strings")
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .ok_or("set_active_tools requires a `tools` array")??;
    harness
        .apply_tool_selection(tools.clone(), expected_tool_revision(msg)?)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"activeTools": tools}))
}

/// Stable JSON projection for the fine-grained agent lifecycle stream.
///
/// Delegates to the shared [`crate::remote::protocol::RemoteEvent`] so the
/// server and the `--connect` client agree on the wire shape by construction.
fn agent_event_json(event: &AgentEvent) -> serde_json::Value {
    crate::rpc::events::project(event)
}

/// Emit a single harness event as a JSON line on stdout. Mirrors the TS
/// `toJsonEvent` projection (here a lossy but stable shape: `type` + the event
/// payload's key fields).
fn emit_json_event(event: &HarnessEvent) {
    let line = match event {
        HarnessEvent::CompactionProgress(e) => {
            serde_json::json!({ "type": "compaction_progress", "lane": e.lane, "manual": e.manual, "active": e.active })
        }
        HarnessEvent::RunStart(e) => serde_json::json!({
            "type": "run_start",
            "lane": e.lane,
            "runId": e.run_id,
        }),
        HarnessEvent::RunEnd(e) => serde_json::json!({
            "type": "run_end",
            "lane": e.lane,
            "runId": e.run_id,
            "outcome": run_end_outcome_str(e.outcome),
            "leafId": e.leaf_id,
        }),
    };
    println!("{line}");
}

fn run_end_outcome_str(o: RunEndOutcome) -> &'static str {
    match o {
        RunEndOutcome::Completed => "completed",
        RunEndOutcome::Aborted => "aborted",
        RunEndOutcome::Failed => "failed",
    }
}

/// Initial input and appearance for an interactive session.
pub struct InteractiveStartup<'a> {
    pub initial: Option<String>,
    pub extra_messages: &'a [String],
    pub initial_images: Vec<ImageContent>,
    pub theme: Option<&'a str>,
    pub no_themes: bool,
}

/// `interactive` mode: uses TUI if terminal supports it, falls back to minimal REPL.
///
/// `event_rx` carries the live `AgentEvent` stream (drained by the TUI to
/// render streaming responses). The REPL fallback ignores it.
///
/// `model_catalog` is the resolved provider's full model list, passed through
/// so the TUI's `/model` selector can display available models (read-only —
/// v1 does not switch models mid-session; see the initial port notes (retired)).
pub async fn interactive(
    harness: &AgentHarness,
    event_rx: Option<tokio::sync::broadcast::Receiver<rpi_agent::AgentEvent>>,
    args: &Args,
    model_catalog: Vec<rpi_ai::Model>,
    startup: InteractiveStartup<'_>,
    reload_context: &crate::session::ReloadContext,
) -> i32 {
    Box::pin(interactive_with_terminal(
        harness,
        event_rx,
        args,
        model_catalog,
        startup,
        reload_context,
        crate::interactive_tui::InteractiveTerminal::Process,
    ))
    .await
}

pub(crate) async fn interactive_with_terminal(
    harness: &AgentHarness,
    event_rx: Option<tokio::sync::broadcast::Receiver<rpi_agent::AgentEvent>>,
    args: &Args,
    model_catalog: Vec<rpi_ai::Model>,
    startup: InteractiveStartup<'_>,
    reload_context: &crate::session::ReloadContext,
    terminal: crate::interactive_tui::InteractiveTerminal,
) -> i32 {
    // ---- Session lifecycle (P1): BeforeTuiStart ----
    // `BeforeTuiStart`: extensions may prepare (connect a server, load a
    // resource) before the interactive UI initializes. Runs with a per-event
    // timeout; a handler returning `EVENT_HANDLER_ABORT` **vetoes** startup —
    // we print the reason and exit without entering the TUI. No-op when no
    // extension subscribes.
    if let Some(reason) = crate::session::dispatch_session_event_async(
        reload_context,
        rpi_plugin_sdk::EventTag::BeforeTuiStart,
    )
    .await
    {
        terminal.report(
            &format!("[rpi] startup vetoed by extension: {reason}"),
            true,
        );
        return crate::app::EXIT_VETOED;
    }

    // Check if TUI is supported
    let force_tui = std::env::var("RPI_FORCE_TUI")
        .map(|v| v == "1")
        .unwrap_or(false);
    let code = if terminal.is_host()
        || (!args.console() && (force_tui || crate::interactive_tui::is_tui_supported()))
    {
        // Use TUI-based interactive mode. The TUI future is intentionally
        // heap-allocated: its large state machine otherwise overflows the
        // default Windows main-thread stack before its body starts polling.
        Box::pin(crate::interactive_tui::interactive_tui_with_terminal(
            harness,
            event_rx,
            args,
            model_catalog,
            startup,
            reload_context,
            terminal,
        ))
        .await
    } else {
        drop(event_rx);
        // The console has no transcript container to hold notes, so
        // the startup notices print as plain lines instead.
        for notice in &reload_context.startup_notices {
            eprintln!("note: {notice}");
        }
        interactive_repl(
            harness,
            args,
            startup.initial,
            startup.extra_messages,
            startup.initial_images,
        )
        .await
    };

    // `SessionShutdown`: the interactive session closed (TUI/REPL returned) —
    // extensions release resources, disconnect, persist state. Fired after the
    // UI returns so it always runs (even on early-return paths inside the TUI).
    // A veto here is **advisory** (the session is already closing) — warn and
    // continue.
    if let Some(reason) = crate::session::dispatch_session_event_async(
        reload_context,
        rpi_plugin_sdk::EventTag::SessionShutdown,
    )
    .await
    {
        tracing::warn!(
            "[rpi] extension vetoed SessionShutdown (ignored, session closing): {reason}"
        );
    }

    code
}

mod console;
pub use console::interactive_repl;

/// Neither print mode nor the console has a transcript export command.
fn session_storage_notice(message: &str) -> String {
    format!(
        "conversation not saved: {message} — the session log is missing this turn \
         and cannot restore it later"
    )
}

#[cfg(test)]
#[path = "rpc/native_dispatch_tests.rs"]
mod native_dispatch_tests;
#[cfg(test)]
#[path = "modes/transcript_page_tests.rs"]
mod transcript_page_tests;

/// Test gap between a prompt's arrival and the run-slot lock, to force the ordering of the `requireActive` check.
#[cfg(test)]
mod steer_gap_test {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    pub(super) static GAP: Mutex<Option<(Arc<Notify>, Arc<Notify>)>> = Mutex::new(None);
    pub(super) async fn pause(id: &str) {
        if id != "steer-gap" {
            return;
        }
        let gap = GAP.lock().unwrap().take();
        if let Some((entered, release)) = gap {
            entered.notify_one();
            release.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use rpi_agent::events::AgentEvent;
    use rpi_agent::types::AgentToolResult;
    use rpi_ai::types::{
        AssistantMessage, Content, StopReason, TextContent, TextContentType, Usage,
    };
    use rpi_harness::session::types::OperationError;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_plugin_reload_replaces_resources_and_clears_mailbox() {
        use tokio::io::AsyncWriteExt;
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path().join("agent");
        std::fs::create_dir(&agent).unwrap();
        let home = crate::config::AgentHome::from_option(Some(agent)).unwrap();
        let args = crate::args::Args {
            trust_override: Some(false),
            no_session: true,
            no_extensions: true,
            no_skills: true,
            no_prompt_templates: true,
            no_context_files: true,
            ..crate::args::Args::default()
        };
        let resolved = crate::provider::resolve(
            &home,
            Some("anthropic"),
            Some(crate::provider::DEFAULT_MODEL_ID),
            None,
            Some("test-key"),
            None,
        )
        .unwrap();
        let (harness, _, context) =
            crate::session::build(&home, &resolved, &args, temp.path(), false)
                .await
                .unwrap();
        let mailbox = context.mailbox.clone();
        // A completed reload swaps in a fresh action bridge and invalidates the old one.
        let bridge_cell = context.action_bridge.clone();
        let original_bridge = bridge_cell.lock().unwrap().clone().expect("startup bridge");
        assert_eq!(
            mailbox.signal(),
            Err(()),
            "no receiver before the loop starts"
        );

        let (mut client, output, task) = {
            let (client, input) = tokio::io::duplex(4096);
            let output = RpcOutput::default();
            let captured = output.clone();
            let ui = context.ui_dialog.clone();
            let session = context.extension_session.clone();
            let task = tokio::spawn(async move {
                rpc_with_native_durable_io(
                    &harness,
                    None,
                    vec![],
                    RpcOptions {
                        ui_dialog: ui,
                        oauth_snapshot: None,
                        extension_session: Some(session),
                        message_updates: crate::args::RpcMessageUpdates::default(),
                        native_durable: false,
                        home: home,
                        reload: Some(context),
                    },
                    true,
                    RpcLifetime::default(),
                    tokio::io::BufReader::new(input),
                    captured,
                )
                .await
            });
            (client, output, task)
        };
        client
            .write_all(b"{\"type\":\"ping\",\"id\":\"before\"}\n")
            .await
            .unwrap();
        output.wait_for(|m| m["id"] == "before").await;
        assert_eq!(
            mailbox.signal(),
            Ok(()),
            "RPC accepts the same reload signal as the TUI"
        );
        client
            .write_all(b"{\"type\":\"ping\",\"id\":\"after\"}\n")
            .await
            .unwrap();
        output.wait_for(|m| m["id"] == "after").await;
        // When idle, the queued reload is applied before reading the next frame.
        let current_bridge = bridge_cell
            .lock()
            .unwrap()
            .clone()
            .expect("bridge after reload");
        assert!(
            !Arc::ptr_eq(&original_bridge, &current_bridge),
            "reload replaced the bridge"
        );
        assert!(
            !original_bridge.is_active(),
            "reload invalidated the old bridge"
        );
        assert!(current_bridge.is_active());
        drop(client);
        assert_eq!(task.await.unwrap(), 0);
        assert_eq!(
            mailbox.signal(),
            Err(()),
            "receiver cleared when the loop ends"
        );
    }

    /// An RPC session over a real reload context with no plugins, skills or
    /// prompt templates, so a reload can be observed through the wire.
    struct ReloadRpc {
        client: tokio::io::DuplexStream,
        output: RpcOutput,
        task: tokio::task::JoinHandle<i32>,
        mailbox: rpi_extensions::ReloadMailbox,
        bridge: crate::session::ActionBridgeCell,
        original_bridge: Arc<rpi_extensions::ActionBridge>,
        _temp: tempfile::TempDir,
    }

    impl ReloadRpc {
        async fn start() -> Self {
            Self::start_with_skills(false).await
        }

        async fn start_with_skills(skills: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let agent = temp.path().join("agent");
            std::fs::create_dir(&agent).unwrap();
            let home = crate::config::AgentHome::from_option(Some(agent)).unwrap();
            let args = crate::args::Args {
                trust_override: Some(false),
                no_session: true,
                no_extensions: true,
                no_skills: !skills,
                no_prompt_templates: true,
                no_context_files: true,
                ..crate::args::Args::default()
            };
            let resolved = crate::provider::resolve(
                &home,
                Some("anthropic"),
                Some(crate::provider::DEFAULT_MODEL_ID),
                None,
                Some("test-key"),
                None,
            )
            .unwrap();
            let (harness, _, context) =
                crate::session::build(&home, &resolved, &args, temp.path(), false)
                    .await
                    .unwrap();
            let mailbox = context.mailbox.clone();
            let bridge = context.action_bridge.clone();
            let original_bridge = bridge.lock().unwrap().clone().expect("startup bridge");
            let (client, input) = tokio::io::duplex(4096);
            let output = RpcOutput::default();
            let captured = output.clone();
            let ui = context.ui_dialog.clone();
            let session = context.extension_session.clone();
            let task = tokio::spawn(async move {
                rpc_with_native_durable_io(
                    &harness,
                    None,
                    vec![],
                    RpcOptions {
                        ui_dialog: ui,
                        oauth_snapshot: None,
                        extension_session: Some(session),
                        message_updates: crate::args::RpcMessageUpdates::default(),
                        native_durable: false,
                        home,
                        reload: Some(context),
                    },
                    true,
                    RpcLifetime::default(),
                    tokio::io::BufReader::new(input),
                    captured,
                )
                .await
            });
            Self {
                client,
                output,
                task,
                mailbox,
                bridge,
                original_bridge,
                _temp: temp,
            }
        }

        async fn command(&mut self, id: u64, mut frame: serde_json::Value) -> serde_json::Value {
            use tokio::io::AsyncWriteExt;
            frame["id"] = serde_json::json!(id);
            self.client
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
            self.output.wait_for(|m| m["id"] == id).await
        }

        /// Configure one controller tool and narrow the active selection to
        /// `read` plus that tool, as a client that replaces `bash` would.
        async fn configure_controller_tool(&mut self) {
            let tool = serde_json::json!({
                "name": "remote_lookup",
                "description": "Remote lookup",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
            });
            let configured = self
                .command(
                    1,
                    serde_json::json!({"type": "configure_external_tools", "tools": [tool]}),
                )
                .await;
            assert_eq!(configured["success"], true, "{configured}");
            let narrowed = self
                .command(2, serde_json::json!({"type": "set_active_tools", "tools": ["read", "remote_lookup"]}))
                .await;
            assert_eq!(narrowed["success"], true, "{narrowed}");
        }

        fn bridge_was_replaced(&self) -> bool {
            let current = self.bridge.lock().unwrap().clone().expect("bridge");
            !Arc::ptr_eq(&self.original_bridge, &current) && !self.original_bridge.is_active()
        }

        async fn assert_controller_tool_kept(&mut self, id: u64) {
            let available = self
                .command(id, serde_json::json!({"type": "get_available_tools"}))
                .await;
            assert_eq!(available["success"], true, "{available}");
            let registered: Vec<&str> = available["data"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|name| name.as_str())
                .collect();
            assert!(registered.contains(&"remote_lookup"), "{available}");
            assert_eq!(
                available["data"]["activeTools"],
                serde_json::json!(["read", "remote_lookup"]),
                "the client's tool selection must survive the reload"
            );
        }

        async fn finish(self) {
            drop(self.client);
            assert_eq!(self.task.await.unwrap(), 0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_observes_reload_models_without_replacing_the_bridge() {
        let mut rpc = ReloadRpc::start().await;
        rpc.command(1, serde_json::json!({"type":"ping"})).await;
        let host = rpc.original_bridge.clone_host();
        std::fs::write(rpc._temp.path().join("agent/models.json"), serde_json::json!({"providers":{
            "anthropic":{"apiKey":"test-key"},
            "local":{"apiKey":"local-key","baseUrl":"http://127.0.0.1:9","models":[{"id":"new-model"}]}
        }}).to_string()).unwrap();
        let result = host.reload_models(serde_json::json!({})).await.unwrap();
        let available = rpc
            .command(2, serde_json::json!({"type":"get_available_models"}))
            .await;
        let models = available["data"]["models"].as_array().unwrap();
        assert_eq!(result["models"], models.len());
        assert!(models
            .iter()
            .any(|m| m["provider"] == "local" && m["id"] == "new-model"));
        let selected = rpc
            .command(
                3,
                serde_json::json!({"type":"set_model", "provider":"local", "modelId":"new-model"}),
            )
            .await;
        assert_eq!(selected["success"], true, "{selected}");
        assert!(rpc.original_bridge.is_active());
        assert!(Arc::ptr_eq(
            &rpc.original_bridge,
            rpc.bridge.lock().unwrap().as_ref().unwrap()
        ));
        rpc.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_plugin_reload_runs_while_controller_tools_are_configured() {
        let mut rpc = ReloadRpc::start().await;
        rpc.configure_controller_tool().await;
        assert_eq!(rpc.mailbox.signal(), Ok(()));
        // The pending reload is applied before the next frame is read.
        let pong = rpc.command(3, serde_json::json!({"type": "ping"})).await;
        assert_eq!(pong["success"], true);
        assert!(
            rpc.bridge_was_replaced(),
            "plugin reload stayed pending while controller tools were configured"
        );
        rpc.assert_controller_tool_kept(4).await;
        rpc.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_client_without_a_shell_refreshes_skills_after_a_plugin_reload() {
        let changes = |output: &RpcOutput| {
            output
                .messages()
                .iter()
                .filter(|m| m["type"] == "extension_commands_changed")
                .count()
        };
        let mut rpc = ReloadRpc::start_with_skills(true).await;
        let configured = rpc
            .command(
                1,
                serde_json::json!({"type": "configure_extension_ui", "commandChanges": true}),
            )
            .await;
        assert_eq!(configured["data"]["commandChanges"], true, "{configured}");
        let mut seen = 0;
        let skill = rpc._temp.path().join("agent/skills/added");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: added\ndescription: Added while running\n---\nBody\n",
        )
        .unwrap();
        assert_eq!(rpc.mailbox.signal(), Ok(()));
        // Query only in response to an event, as a client would. This session
        // has no plugins, so only the finished reload can report the change.
        let refreshed = async {
            for id in 2.. {
                while changes(&rpc.output) == seen {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                seen = changes(&rpc.output);
                let page = rpc
                    .command(
                        id,
                        serde_json::json!({"type": "get_context_inventory", "group": "skills", "name": "added"}),
                    )
                    .await;
                if page["data"].to_string().contains("Added while running") {
                    break;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), refreshed)
            .await
            .expect("a command change must follow the installed skills");
        rpc.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_explicit_reload_keeps_controller_tools() {
        let mut rpc = ReloadRpc::start().await;
        rpc.configure_controller_tool().await;
        let reloaded = rpc
            .command(3, serde_json::json!({"type": "reload_resources"}))
            .await;
        assert_eq!(reloaded["success"], true, "{reloaded}");
        assert_eq!(reloaded["data"]["hadErrors"], false, "{reloaded}");
        assert!(rpc.bridge_was_replaced());
        rpc.assert_controller_tool_kept(4).await;
        rpc.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_reload_without_controller_selection_applies_new_defaults() {
        let mut rpc = ReloadRpc::start().await;
        std::fs::write(
            rpc._temp.path().join("agent/settings.json"),
            r#"{"defaultTools":["bash"]}"#,
        )
        .unwrap();
        let reload = rpc
            .command(3, serde_json::json!({"type": "reload_resources"}))
            .await;
        assert_eq!(reload["data"]["hadErrors"], false, "{reload}");
        let tools = rpc
            .command(4, serde_json::json!({"type": "get_available_tools"}))
            .await;
        let effective = tools["data"]["effectiveActiveTools"].as_array().unwrap();
        assert!(effective.iter().any(|name| name == "bash"), "{tools}");
        assert!(!effective.iter().any(|name| name == "read"), "{tools}");
        rpc.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_reload_rejects_losing_the_last_selected_tool() {
        for use_mailbox in [false, true] {
            let mut rpc = ReloadRpc::start().await;
            rpc.configure_controller_tool().await;
            let selected = rpc
                .command(
                    3,
                    serde_json::json!({"type": "set_active_tools", "tools": ["read"]}),
                )
                .await;
            assert_eq!(selected["success"], true, "{selected}");
            std::fs::write(
                rpc._temp.path().join("agent/settings.json"),
                r#"{"defaultTools":["bash"]}"#,
            )
            .unwrap();
            if use_mailbox {
                assert_eq!(rpc.mailbox.signal(), Ok(()));
                let pong = rpc.command(4, serde_json::json!({"type": "ping"})).await;
                assert_eq!(pong["success"], true, "{pong}");
            } else {
                let outcome = rpc
                    .command(4, serde_json::json!({"type": "reload_resources"}))
                    .await;
                assert_eq!(outcome["data"]["hadErrors"], true, "{outcome}");
                assert!(
                    outcome["data"]["summary"]
                        .as_str()
                        .unwrap()
                        .contains("no explicitly selected tool"),
                    "{outcome}"
                );
            }
            assert!(rpc.original_bridge.is_active());
            assert!(!rpc.bridge_was_replaced());
            let available = rpc
                .command(5, serde_json::json!({"type": "get_available_tools"}))
                .await;
            assert_eq!(
                available["data"]["activeTools"],
                serde_json::json!(["read"]),
                "{available}"
            );
            assert_eq!(
                available["data"]["effectiveActiveTools"],
                serde_json::json!(["read"]),
                "{available}"
            );
            let selected = rpc
                .command(
                    6,
                    serde_json::json!({"type": "set_active_tools", "tools": ["remote_lookup"]}),
                )
                .await;
            assert_eq!(selected["success"], true, "{selected}");
            let available = rpc
                .command(7, serde_json::json!({"type": "get_available_tools"}))
                .await;
            assert_eq!(
                available["data"]["effectiveActiveTools"],
                serde_json::json!(["remote_lookup"]),
                "{available}"
            );
            rpc.finish().await;
        }
    }

    #[test]
    fn provider_update_targets_the_first_chat_model_and_preserves_other_kinds() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let home = crate::config::AgentHome::from_option(Some(temp.path().to_owned())).unwrap();
        let path = temp.path().join("models.json");
        let request = json!({"provider":"gateway", "modelId":"chat-new", "api":"openai-completions",
            "baseUrl":"https://example.test/v1"});
        let original = json!({"providers":{"gateway":{"api":"openai-completions","models":[
            {"id":"draw","type":"image","output":["image"]},
            {"id":"classify","type":"classifier"}
        ]}}});
        let bytes = serde_json::to_vec(&original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert!(rpc_update_provider_config(&request, &home)
            .unwrap_err()
            .contains("no chat model"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);

        let mut mixed = original.clone();
        mixed["providers"]["gateway"]["models"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"chat-old"}));
        std::fs::write(&path, serde_json::to_vec(&mixed).unwrap()).unwrap();
        rpc_update_provider_config(&request, &home).unwrap();
        let saved = home.models_config().unwrap();
        let config = &saved.providers["gateway"];
        assert_eq!(
            serde_json::to_value(&config.models[..2]).unwrap(),
            original["providers"]["gateway"]["models"]
        );
        let chat = crate::config::provider_to_models("gateway", config).unwrap();
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0].id, "chat-new");
    }

    #[test]
    fn provider_update_preserves_image_input_unless_changed_or_replaced() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let home = crate::config::AgentHome::from_option(Some(temp.path().to_owned())).unwrap();
        let mut request = json!({"provider":"gateway", "modelId":"vision-model", "api":"openai-responses",
            "baseUrl":"https://example.test/v1", "apiKey":"fixture-key", "supportsImages":true});
        rpc_set_provider_config(&request, &home).unwrap();
        let saved_input = || {
            home.models_config().unwrap().providers["gateway"].models[0]
                .input
                .clone()
        };
        request.as_object_mut().unwrap().remove("supportsImages");
        request["modelName"] = json!("Updated name");
        rpc_update_provider_config(&request, &home).unwrap();
        assert_eq!(saved_input(), Some(vec!["text".into(), "image".into()]));
        request["supportsImages"] = json!(false);
        rpc_update_provider_config(&request, &home).unwrap();
        assert_eq!(saved_input(), Some(vec!["text".into()]));
        request.as_object_mut().unwrap().remove("supportsImages");
        request["modelId"] = json!("another-model");
        rpc_update_provider_config(&request, &home).unwrap();
        assert_eq!(saved_input(), None);
    }

    #[test]
    fn rpc_model_selection_disambiguates_provider_and_id_by_exact_case() {
        use rpi_ai::{Api, Model};
        use serde_json::json;
        let model = |provider: &str, id: &str, url: &str| {
            Model::new(id, id, Api::AnthropicMessages, provider, url)
        };
        let catalog = [
            model("MyProvider", "foomodel", "https://a.test"),
            model("myprovider", "FooModel", "https://b.test"),
            model("myprovider", "foomodel", "https://c.test"),
        ];
        let available = rpc_get_available_models(&catalog);
        assert_eq!(available["exactProviderMatch"], true);
        let descriptors = available["models"].as_array().unwrap();
        assert_eq!(descriptors.len(), catalog.len());
        for (model, descriptor) in catalog.iter().zip(descriptors) {
            let request = json!({"provider":descriptor["provider"], "modelId":descriptor["id"]});
            assert_eq!(rpc_resolve_model(&catalog, &request).unwrap(), model);
        }
        for request in [
            json!({"provider":"MYPROVIDER", "modelId":"foomodel"}),
            json!({"provider":"myprovider", "modelId":"FOOMODEL"}),
        ] {
            assert!(rpc_resolve_model(&catalog, &request)
                .unwrap_err()
                .contains("ambiguous"));
        }
        let duplicate = [catalog[0].clone(), catalog[0].clone()];
        let request = json!({"provider":"MyProvider", "modelId":"foomodel"});
        assert!(rpc_resolve_model(&duplicate, &request)
            .unwrap_err()
            .contains("ambiguous"));
    }

    #[test]
    fn rpc_model_selection_keeps_unique_case_insensitive_and_legacy_bare_matches() {
        use rpi_ai::{Api, Model};
        use serde_json::json;
        let catalog = [
            Model::new("Foo", "A", Api::AnthropicMessages, "first", ""),
            Model::new("foo", "B", Api::AnthropicMessages, "second", ""),
        ];
        let request = json!({"provider":"SECOND", "model":"FOO"});
        assert_eq!(rpc_resolve_model(&catalog, &request).unwrap(), &catalog[1]);
        let bare = json!({"modelId":"foo"});
        assert_eq!(rpc_resolve_model(&catalog, &bare).unwrap(), &catalog[0]);
        let unknown = json!({"provider":"other", "modelId":"foo"});
        assert_eq!(
            rpc_resolve_model(&catalog, &unknown).unwrap_err(),
            "unknown model: foo"
        );
        assert!(rpc_resolve_model(&catalog, &json!({})).is_err());
    }

    #[test]
    fn native_provider_rpc_round_trips_declared_model_capabilities() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let home = crate::config::AgentHome::from_option(Some(temp.path().to_owned())).unwrap();
        let levels = json!([
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent"
        ]);
        let mut request = json!({
            "provider": "gateway", "modelId": "reasoner", "api": "openai-responses",
            "baseUrl": "https://example.test/v1", "apiKey": "fixture", "reasoning": true,
            "supportsImages": true, "contextWindow": 272000, "supportedThinkingLevels": levels
        });
        rpc_set_provider_config(&request, &home).unwrap();
        request
            .as_object_mut()
            .unwrap()
            .remove("supportedThinkingLevels");
        request.as_object_mut().unwrap().remove("reasoning");
        rpc_update_provider_config(&request, &home).unwrap();
        let config = home.models_config().unwrap();
        let models =
            crate::config::provider_to_models("gateway", &config.providers["gateway"]).unwrap();
        assert_eq!(
            rpc_protocol::model_descriptor(&models[0])["supportedThinkingLevels"],
            levels
        );
        assert_eq!(
            serde_json::to_value(models[0].supported_thinking_levels()).unwrap(),
            levels
        );
        assert!(models[0].input.contains(&rpi_ai::InputModality::Image));
        request["supportedThinkingLevels"] = json!(["invalid label"]);
        assert!(rpc_update_provider_config(&request, &home).is_err());
    }

    #[tokio::test]
    async fn json_batch_releases_subscriptions_between_invocations() {
        use rpi_ai::providers::faux::{FauxProvider, FauxScript};

        let provider = FauxProvider::new(
            FauxScript::new()
                .with_text("one")
                .with_text("two")
                .with_text("three"),
        );
        let (agent_events, _) = tokio::sync::broadcast::channel(64);
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            agent_emitter: Some(Arc::new(rpi_agent::events::BroadcastEmitter::from_sender(
                agent_events.clone(),
            ))),
            ..Default::default()
        })
        .await
        .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        for (prompt, extras) in [("first", vec!["follow-up".into()]), ("second", vec![])] {
            let captured = Arc::clone(&events);
            let result = json_with_harness_events(
                &harness,
                Some(prompt.into()),
                &extras,
                vec![],
                Some(agent_events.subscribe()),
                Arc::new(move |event| captured.lock().unwrap().push(event.type_tag())),
            )
            .await;
            assert_eq!(result, 0);
            assert_eq!(agent_events.receiver_count(), 0);
        }
        assert_eq!(
            *events.lock().unwrap(),
            [
                "run_start",
                "run_end",
                "run_start",
                "run_end",
                "run_start",
                "run_end"
            ]
        );
    }

    /// `get_queue` reports `NextRun` as `nextRun`; editing that item in the
    /// Web UI cancels it and re-submits the reported name. It must not be
    /// rejected as an unknown queue kind (see `is_next_run_queue`).
    #[test]
    fn next_run_queue_alias_accepts_get_queue_spelling() {
        for spelling in ["nextTurn", "next_run", "nextRun"] {
            assert!(is_next_run_queue(spelling), "{spelling}");
        }
        assert!(!is_next_run_queue("steer"));
        assert!(!is_next_run_queue("followUp"));
        assert!(!is_next_run_queue("next-run"));
    }

    /// Regression: the abort reply must carry the reclaimed queue back instead
    /// of only `{aborted:true}`, and each queue must be reported separately.
    #[test]
    fn abort_response_hands_back_the_reclaimed_queues() {
        let user = |text: &str| {
            rpi_agent::AgentMessage::User(rpi_ai::types::UserMessage::new(
                rpi_ai::types::UserContent::Text(text.to_string()),
                0,
            ))
        };
        let result = rpi_harness::agent_harness::AbortResult {
            run_id: "run-1".to_string(),
            steer: vec![user("S")],
            follow_up: vec![user("F")],
        };

        let reply = abort_response(&result);
        assert_eq!(reply["aborted"], serde_json::json!(true));
        assert_eq!(reply["steer"][0]["text"], serde_json::json!("S"));
        assert_eq!(reply["followUp"][0]["text"], serde_json::json!("F"));
        // Steering must not absorb the follow-up entry.
        assert_eq!(reply["steer"].as_array().unwrap().len(), 1);

        // The wrapper-cancellation path reports the same shape.
        assert_eq!(
            reclaimed_payload(&result),
            serde_json::json!({
                "steer": reply["steer"].clone(),
                "followUp": reply["followUp"].clone(),
            })
        );
    }

    include!("rpc/external_tools_configuration_tests.rs");
    include!("rpc/session_tools_tests.rs");
    include!("rpc/external_tools_lifecycle_tests.rs");
    include!("rpc/external_tools_abort_outcome_tests.rs");

    #[tokio::test]
    async fn resource_selection_binding_is_protected_for_scoped_and_unscoped_public_appends() {
        use rpi_extensions::RuntimeActionHost;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let (host, cell) = crate::extensions_actions::HarnessActionHost::new_empty(
            vec![],
            std::env::temp_dir(),
            tokio::runtime::Handle::current(),
            Default::default(),
            rpi_extensions::ToolCallContext::default(),
        );
        crate::extensions_actions::HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
        let (_, session_id, leaf_id) = branch_snapshot(
            &harness,
            &branch_entry_query(&serde_json::json!({"customTypes":["rpi.value"]})).unwrap(),
        )
        .await
        .unwrap();
        let guard = serde_json::json!({
            "sessionId": session_id, "leafId": leaf_id,
            "customType": "rpi.value", "entryId": null
        });
        for key in ["rpi.resource-selection.v1", "rpi.resource-inventory.v1"] {
            for value in [serde_json::Value::Null, serde_json::json!({"forged":true})] {
                for scoped in [false, true] {
                    let mut request = serde_json::json!({
                        "customType":"rpi.value", "data":{"key":key,"value":value}
                    });
                    if scoped {
                        request["expected"] = guard.clone();
                    }
                    assert!(rpc_append_entry(&harness, &request)
                        .await
                        .unwrap_err()
                        .contains("host-owned"));
                    assert!(host
                        .append_entry(request)
                        .await
                        .unwrap_err()
                        .contains("host-owned"));
                }
            }
        }
        let request = serde_json::json!({
            "customType":"rpi.value", "data":{"key":"user.preference","value":1},
            "expected":guard
        });
        assert_eq!(host.append_entry(request).await.unwrap()["scoped"], true);
    }

    #[tokio::test]
    async fn branch_snapshot_guards_and_outbox_acknowledgements_cross_the_runtime_action_boundary()
    {
        use rpi_extensions::RuntimeActionHost;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let (host, cell) = crate::extensions_actions::HarnessActionHost::new_empty(
            vec![],
            std::env::temp_dir(),
            tokio::runtime::Handle::current(),
            Default::default(),
            rpi_extensions::ToolCallContext::default(),
        );
        crate::extensions_actions::HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
        // Preview's CAS API must not bypass main's host-owned binding guard.
        let before = harness
            .session()
            .find_entries(&EntryQuery::default())
            .await
            .unwrap();
        let values = host
            .get_session_branch(serde_json::json!({"customTypes":["rpi.value"]}))
            .await
            .unwrap();
        for key in ["rpi.resource-selection.v1", "rpi.resource-inventory.v1"] {
            let forged = serde_json::json!({
                "customType":"rpi.value", "data":{"key":key,"value":{}},
                "expected":{"sessionId":values["sessionId"],"leafId":values["leafId"],"customType":"rpi.value","entryId":null}
            });
            assert!(host
                .append_entry(forged.clone())
                .await
                .unwrap_err()
                .contains("host-owned"));
            assert!(rpc_append_entry(&harness, &forged)
                .await
                .unwrap_err()
                .contains("host-owned"));
        }
        assert_eq!(
            harness
                .session()
                .find_entries(&EntryQuery::default())
                .await
                .unwrap(),
            before
        );
        let snapshot = host
            .get_session_branch(
                serde_json::json!({"customTypes":["goal-state"],"limit":1,"order":"newestFirst"}),
            )
            .await
            .unwrap();
        let expected = serde_json::json!({"sessionId":snapshot["sessionId"],"leafId":snapshot["leafId"],"customType":"goal-state","entryId":null});
        let mutation =
            serde_json::json!({"customType":"goal-state","data":{"goal":"A"},"expected":expected});
        let ack = host.append_entry(mutation.clone()).await.unwrap();
        assert_eq!(ack["scoped"], true);
        assert!(host.append_entry(mutation.clone()).await.is_err());
        assert!(rpc_append_entry(&harness, &mutation).await.is_err());
        for _ in 0..2 {
            let snapshot = host.get_session_branch(serde_json::json!({"customTypes":["goal-state"],"limit":1,"order":"newestFirst"})).await.unwrap();
            let expected = serde_json::json!({"sessionId":snapshot["sessionId"],"leafId":snapshot["leafId"],"customType":"goal-state","entryId":ack["entryId"]});
            let notice = host.append_entry(serde_json::json!({"expected":expected,"outboxKey":"r1","message":{
                "kind":"custom","role":"custom","content":[{"type":"text","text":"Goal A"}],"data":{"customType":"goal"},"timestamp":1
            }})).await.unwrap();
            assert_eq!(notice["scoped"], true);
        }
        let entries = harness
            .session()
            .find_entries(&EntryQuery {
                outbox_key: Some("r1".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        let snapshot = host
            .get_session_branch(serde_json::json!({"customTypes":["goal-state"],"limit":1}))
            .await
            .unwrap();
        let expected = serde_json::json!({"sessionId":snapshot["sessionId"],"leafId":snapshot["leafId"],"customType":"goal-state","entryId":ack["entryId"]});
        let rpc_ack = rpc_append_entry(
            &harness,
            &serde_json::json!({"customType":"goal-state","data":{"goal":"B"},"expected":expected}),
        )
        .await
        .unwrap();
        assert_eq!(rpc_ack["scoped"], true);
        assert!(rpc_ack["entryId"].as_str().is_some_and(|id| !id.is_empty()));
    }

    #[tokio::test]
    async fn session_branch_exact_type_identities_round_trip_rpc_and_actions() {
        use rpi_extensions::RuntimeActionHost;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let (host, cell) = crate::extensions_actions::HarnessActionHost::new_empty(
            vec![],
            std::env::temp_dir(),
            tokio::runtime::Handle::current(),
            Default::default(),
            rpi_extensions::ToolCallContext::default(),
        );
        crate::extensions_actions::HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
        let names = ["alpha", " alpha ", "beta", " beta "];
        for (index, name) in names.iter().enumerate() {
            let args = serde_json::json!({"customType": name, "data": {"n": index}});
            if index % 2 == 0 {
                host.append_entry(args).await.unwrap();
            } else {
                rpc_append_entry(&harness, &args).await.unwrap();
            }
        }
        let mut input = String::new();
        let mut expected = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let args = serde_json::json!({"customTypes": [name]});
            let mut result = host.get_session_branch(args.clone()).await.unwrap();
            assert_eq!(
                result.as_object_mut().unwrap().remove("scopedSend"),
                Some(serde_json::json!(true))
            );
            assert_eq!(result["count"], 1);
            assert_eq!(result["entries"][0]["customType"], *name);
            assert_eq!(result["entries"][0]["data"]["n"], index);
            let mut envelope = args;
            envelope["type"] = serde_json::json!("get_session_branch");
            envelope["id"] = serde_json::json!(index);
            input.push_str(&format!("{envelope}\n"));
            expected.push(result);
        }
        let output = RpcOutput::default();
        assert_eq!(
            rpc_with_io(
                &harness,
                None,
                vec![],
                rpi_extensions::UiDialogMailbox::new(),
                None,
                crate::args::RpcMessageUpdates::default(),
                tokio::io::BufReader::new(input.as_bytes()),
                output.clone(),
            )
            .await,
            0
        );
        let messages = output.messages();
        for (index, expected) in expected.into_iter().enumerate() {
            let response = messages
                .iter()
                .find(|message| message["id"] == index)
                .unwrap();
            assert_eq!(response["data"], expected);
        }
    }

    #[tokio::test]
    async fn session_branch_filters_merge_and_respect_fork_bounds() {
        use rpi_harness::session::types::{ForkOptions, ForkPosition, SessionRepo};
        use rpi_harness::session::{CounterIdGenerator, FakeClock, InMemorySessionRepo, Session};
        let repo = InMemorySessionRepo::new(
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        );
        let storage = repo.create(&Default::default()).await.unwrap();
        let session = Session::new(Arc::new(storage), None);
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            session,
            ..Default::default()
        })
        .await
        .unwrap();
        let session = harness.session();
        let empty = rpc_get_session_branch(
            &harness,
            &serde_json::json!({"customTypes":["alpha","beta"]}),
        )
        .await
        .unwrap();
        assert_eq!(empty["entries"], serde_json::json!([]));
        assert_eq!(empty["filtered"], true);
        let mut ids = Vec::new();
        let mut fork_target = None;
        for (index, kind) in ["alpha", "noise", "beta", "alpha", "noise", "beta"]
            .into_iter()
            .enumerate()
        {
            if index == 2 {
                fork_target = Some(
                    session
                        .append_message(rpi_agent::AgentMessage::User(UserMessage::new(
                            "fork target",
                            0,
                        )))
                        .await
                        .unwrap(),
                );
            }
            ids.push(session.append_custom_entry(kind, None).await.unwrap());
        }
        // Neither ordinary messages nor durable lane records are custom entries.
        session
            .append_message(rpi_agent::AgentMessage::User(UserMessage::new("noise", 0)))
            .await
            .unwrap();
        session
            .append_record(
                serde_json::from_value(serde_json::json!({
                    "type":"usage", "id":"usage-noise", "seq":0, "timestamp":0,
                    "lane":"main", "usage":Usage::zero(), "cause":"adjustment"
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let run = |args| {
            let harness = &harness;
            async move { rpc_get_session_branch(harness, &args).await.unwrap() }
        };
        let all = run(serde_json::json!({"customTypes":["alpha","beta","alpha"]})).await;
        let entry_ids = |value: &serde_json::Value| -> Vec<String> {
            value["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            entry_ids(&all),
            vec![
                ids[0].clone(),
                ids[2].clone(),
                ids[3].clone(),
                ids[5].clone()
            ]
        );
        assert_eq!(all["count"], 4);
        assert_eq!(all["filtered"], true);
        let cursor = all["entries"][1]["seq"].as_u64().unwrap();
        for (order, expected) in [
            (
                "oldestFirst",
                vec![ids[0].clone(), ids[2].clone(), ids[3].clone()],
            ),
            (
                "newestFirst",
                vec![ids[5].clone(), ids[3].clone(), ids[2].clone()],
            ),
        ] {
            let result =
                run(serde_json::json!({"customTypes":["alpha","beta"], "order":order, "limit":3}))
                    .await;
            assert_eq!(entry_ids(&result), expected);
            let result = run(serde_json::json!({"customTypes":["alpha","beta"], "order":order, "afterSeq":cursor, "limit":1})).await;
            assert_eq!(
                entry_ids(&result),
                vec![if order == "oldestFirst" {
                    ids[3].clone()
                } else {
                    ids[0].clone()
                }]
            );
        }
        let single = run(serde_json::json!({"customTypes":["beta"], "afterSeq":all["entries"][3]["seq"], "order":"newestFirst", "limit":1})).await;
        assert_eq!(entry_ids(&single), vec![ids[2].clone()]);

        // Rewind and append: old descendants and other lanes must not leak in.
        session.move_lane("main", Some(&ids[2])).await.unwrap();
        let branch_tip = session.append_custom_entry("alpha", None).await.unwrap();
        session.create_lane("other", Some(&ids[5])).await.unwrap();
        let branch = run(serde_json::json!({"customTypes":["alpha","beta"]})).await;
        assert_eq!(
            entry_ids(&branch),
            vec![ids[0].clone(), ids[2].clone(), branch_tip]
        );
        let empty =
            run(serde_json::json!({"customTypes":["alpha","beta"], "afterSeq":u64::MAX - 1})).await;
        assert!(entry_ids(&empty).is_empty());

        // Fork before the message preceding beta; custom entries remain covered.
        let fork = repo
            .fork(
                &session.storage().metadata(),
                &Default::default(),
                &ForkOptions::Branch {
                    entry_id: fork_target,
                    position: Some(ForkPosition::Before),
                },
            )
            .await
            .unwrap();
        harness
            .set_session(Session::new(Arc::new(fork), None))
            .await
            .unwrap();
        let forked = run(
            serde_json::json!({"customTypes":["alpha","beta"], "order":"newestFirst", "limit":2}),
        )
        .await;
        assert_eq!(entry_ids(&forked), vec![ids[0].clone()]);
    }

    #[tokio::test]
    async fn session_branch_rpc_and_action_share_strict_query_behavior() {
        use rpi_extensions::RuntimeActionHost;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let (host, cell) = crate::extensions_actions::HarnessActionHost::new_empty(
            vec![],
            std::env::temp_dir(),
            tokio::runtime::Handle::current(),
            Default::default(),
            rpi_extensions::ToolCallContext::default(),
        );
        crate::extensions_actions::HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
        // AppendEntry deliberately keeps its distinct singular write protocol.
        host.append_entry(serde_json::json!({"customType":"alpha", "data":{"n":1}}))
            .await
            .unwrap();
        rpc_append_entry(
            &harness,
            &serde_json::json!({"customType":"beta", "data":{"n":2}}),
        )
        .await
        .unwrap();
        let valid =
            serde_json::json!({"customTypes":["alpha","beta"], "limit":1, "order":"newestFirst"});
        let mut expected = host.get_session_branch(valid.clone()).await.unwrap();
        assert_eq!(
            expected.as_object_mut().unwrap().remove("scopedSend"),
            Some(serde_json::json!(true))
        );
        assert_eq!(expected["entries"][0]["customType"], "beta");
        let mut requests = vec![serde_json::json!({})];
        for key in [
            "customType",
            "custom_type",
            "custom_types",
            "after_seq",
            "unknown",
        ] {
            let value = if key == "after_seq" {
                serde_json::json!(0)
            } else {
                serde_json::json!("alpha")
            };
            requests.push(serde_json::json!({key:value.clone()}));
            let mut mixed = valid.clone();
            mixed[key] = value;
            requests.push(mixed);
        }
        let mut input = String::new();
        let mut envelope = valid;
        envelope["type"] = serde_json::json!("get_session_branch");
        envelope["id"] = serde_json::json!("modern");
        input.push_str(&format!("{envelope}\n"));
        for (index, args) in requests.iter().enumerate() {
            let error = host.get_session_branch(args.clone()).await.unwrap_err();
            assert!(error.contains("get_session_branch"), "{error}");
            let mut envelope = args.clone();
            envelope["type"] = serde_json::json!("get_session_branch");
            envelope["id"] = serde_json::json!(index);
            assert_eq!(
                rpc_get_session_branch(&harness, &envelope)
                    .await
                    .unwrap_err(),
                error
            );
            input.push_str(&format!("{envelope}\n"));
        }
        let output = RpcOutput::default();
        assert_eq!(
            rpc_with_io(
                &harness,
                None,
                vec![],
                rpi_extensions::UiDialogMailbox::new(),
                None,
                crate::args::RpcMessageUpdates::default(),
                tokio::io::BufReader::new(input.as_bytes()),
                output.clone(),
            )
            .await,
            0
        );
        let messages = output.messages();
        assert_eq!(
            messages.iter().find(|m| m["id"] == "modern").unwrap()["data"],
            expected
        );
        for index in 0..requests.len() {
            let response = messages.iter().find(|m| m["id"] == index).unwrap();
            assert_eq!(response["success"], false, "{response}");
        }
    }

    #[tokio::test]
    async fn rpc_available_skills_returns_loaded_names_only() {
        use rpi_harness::types::{AgentHarnessOptions, AgentHarnessResources, Skill};

        let harness = AgentHarness::create(AgentHarnessOptions {
            resources: AgentHarnessResources {
                skills: Some(vec![Skill {
                    name: "manual".into(),
                    description: "Manual invocation only".into(),
                    content: "Skill body".into(),
                    file_path: "skills/manual/SKILL.md".into(),
                    disable_model_invocation: Some(true),
                }]),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let output = RpcOutput::default();
        let request = b"{\"id\":1,\"type\":\"get_available_skills\"}\n";
        assert_eq!(
            rpc_with_io(
                &harness,
                None,
                vec![],
                rpi_extensions::UiDialogMailbox::new(),
                None,
                crate::args::RpcMessageUpdates::default(),
                tokio::io::BufReader::new(request.as_slice()),
                output.clone(),
            )
            .await,
            0
        );
        let messages = output.messages();
        let response = messages.iter().find(|message| message["id"] == 1).unwrap();
        assert_eq!(response["success"], true);
        assert_eq!(response["data"], serde_json::json!({"skills": ["manual"]}));
    }

    #[tokio::test]
    async fn rpc_commands_list_and_execute_registered_handler() {
        extern "C" fn echo(
            input: rpi_plugin_sdk::StbStringRef,
            out: *mut rpi_plugin_sdk::StbString,
            _: *mut std::ffi::c_void,
        ) -> i32 {
            // SAFETY: the RPC invoker provides live input and output pointers.
            unsafe {
                *out = rpi_plugin_sdk::StbString::from_string(input.as_str().to_owned());
            }
            0
        }
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        registry.register_command(
            "echo".into(),
            "Echo arguments".into(),
            echo,
            std::ptr::null_mut(),
        );
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let output = RpcOutput::default();
        let input = concat!(
            "{\"id\":1,\"type\":\"get_commands\"}\n",
            "{\"id\":2,\"type\":\"execute_command\",\"command\":\"/echo\",\"args\":\"hello world\"}\n",
            "{\"id\":3,\"type\":\"execute_command\",\"command\":\"missing\"}\n",
            "{\"id\":4,\"type\":\"execute_command\",\"command\":\"echo\",\"args\":42}\n"
        );
        assert_eq!(
            rpc_with_io(
                &harness,
                None,
                vec![],
                rpi_extensions::UiDialogMailbox::new(),
                Some(Arc::new(registry.snapshot())),
                crate::args::RpcMessageUpdates::default(),
                tokio::io::BufReader::new(input.as_bytes()),
                output.clone()
            )
            .await,
            0
        );
        let messages = output.messages();
        let response = |id| messages.iter().find(|m| m["id"] == id).unwrap();
        assert_eq!(response(1)["data"]["commands"][0]["name"], "echo");
        assert_eq!(
            response(2)["data"],
            serde_json::json!({"command":"/echo", "args":"hello world"})
        );
        assert_eq!(response(3)["success"], false);
        assert_eq!(response(4)["success"], false);
        assert_eq!(rpc_get_commands(None), serde_json::json!({"commands":[]}));
    }

    #[test]
    fn rpc_auth_status_includes_oauth_providers_without_available_models() {
        extern "C" fn unused_oauth(
            _: rpi_plugin_sdk::StbStringRef,
            _: *mut rpi_plugin_sdk::StbString,
            _: *mut std::ffi::c_void,
        ) -> i32 {
            1
        }
        let directory = tempfile::tempdir().unwrap();
        let home = crate::config::AgentHome::from_option(Some(directory.path().into())).unwrap();
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        assert!(
            !registry.register_oauth_provider(rpi_extensions::RegisteredOAuthProvider {
                plugin: "fixture".into(),
                manifest_json: serde_json::json!({"id": "oauth-only"}).to_string(),
                request_fn: unused_oauth,
                control_fn: None,
                plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
                user_data: std::ptr::null_mut(),
            })
        );
        let snapshot = Some(Arc::new(registry.snapshot()));
        let status = rpc_get_auth_status(&[], snapshot.as_ref(), &home);
        let row = status["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["provider"] == "oauth-only")
            .expect("non-catalog OAuth provider can be discovered before signing in");
        assert_eq!(row["oauthAvailable"], true);
        assert_eq!(row["ready"], false);
        assert_eq!(row["oauth"], false);
    }

    #[test]
    fn rpc_auth_status_shares_header_readiness_and_expired_token_state() {
        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        struct RestoreConfig(Option<std::ffi::OsString>);
        impl Drop for RestoreConfig {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }
        let _restore = RestoreConfig(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let directory = tempfile::tempdir().unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, directory.path());
        std::fs::write(directory.path().join("models.json"), serde_json::json!({"providers": {
            "header-gateway": {"api":"openai-completions", "headers":{"Authorization":"Bearer header-secret"}, "models":[{"id":"model"}]},
            "expired-account": {"api":"openai-completions", "models":[]}
        }}).to_string()).unwrap();
        std::fs::write(directory.path().join("auth.json"), serde_json::json!({
            "expired-account": {"type":"oauth", "access":"expired-secret", "refresh":"refresh-secret", "expires":1}
        }).to_string()).unwrap();
        let status = rpc_get_auth_status(&[], None, &crate::config::AgentHome::process());
        let providers = status["providers"].as_array().unwrap();
        let header = providers
            .iter()
            .find(|row| row["provider"] == "header-gateway")
            .unwrap();
        assert_eq!(header["ready"], true);
        assert_eq!(header["source"], "headers");
        assert_eq!(header["status"], "ready");
        let expired = providers
            .iter()
            .find(|row| row["provider"] == "expired-account")
            .unwrap();
        assert_eq!(expired["ready"], false);
        assert_eq!(expired["status"], "expired");
        assert!(!status.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn rpc_auth_writes_and_status_read_the_explicit_agent_home() {
        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        struct RestoreConfig(Option<std::ffi::OsString>);
        impl Drop for RestoreConfig {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
                    None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
                }
            }
        }
        let _restore = RestoreConfig(std::env::var_os(crate::config::CONFIG_DIR_ENV));
        let process_home = tempfile::tempdir().unwrap();
        let session_home = tempfile::tempdir().unwrap();
        std::env::set_var(crate::config::CONFIG_DIR_ENV, process_home.path());
        std::fs::write(process_home.path().join("models.json"), serde_json::json!({
            "providers": {
                "alpha": {"api":"anthropic-messages","apiKey":"key-alpha","models":[{"id":"alpha-model"}]}
            }
        }).to_string()).unwrap();

        let session_home_value =
            crate::config::AgentHome::from_option(Some(session_home.path().to_path_buf())).unwrap();
        let reply = rpc_set_api_key(
            &serde_json::json!({"provider": "beta", "apiKey": "TENANT-B-SECRET"}),
            &session_home_value,
        )
        .await
        .unwrap();
        assert_eq!(reply["ready"], true);

        // The secret lands in the selected home, never in the process home
        // inherited from RPI_CODING_AGENT_DIR.
        let session_auth = std::fs::read_to_string(session_home.path().join("auth.json")).unwrap();
        assert!(session_auth.contains("TENANT-B-SECRET"));
        assert!(!process_home.path().join("auth.json").exists());

        // A provider catalog that lives only in the selected home is visible;
        // the process home's catalog is not.
        std::fs::write(
            session_home.path().join("models.json"),
            serde_json::json!({
                "providers": {
                    "beta": {"api":"anthropic-messages","models":[{"id":"beta-model"}]}
                }
            })
            .to_string(),
        )
        .unwrap();
        let status = rpc_get_auth_status(&[], None, &session_home_value);
        let providers = status["providers"].as_array().unwrap();
        let beta = providers
            .iter()
            .find(|row| row["provider"] == "beta")
            .unwrap();
        assert_eq!(beta["ready"], true);
        assert_eq!(beta["source"], "auth.json");
        // A provider that exists only in the process home must not leak into
        // the session home's status.
        assert!(providers.iter().all(|row| row["provider"] != "alpha"));
        assert!(!status.to_string().contains("TENANT-B-SECRET"));
    }

    #[test]
    fn oauth_display_drops_token_like_fields() {
        let display = oauth_display(&serde_json::json!({
            "display": {
                "title": "Sign in",
                "url": "https://example.test/authorize",
                "instructions": ["Paste the code"],
                "access_token": "secret-access",
                "refresh_token": "secret-refresh",
            }
        }));
        assert_eq!(display["title"], "Sign in");
        assert!(display.get("access_token").is_none());
        assert!(display.get("refresh_token").is_none());
    }

    #[test]
    fn rpc_message_text_joins_content_blocks_with_real_newlines() {
        let text = rpc_message_text(&serde_json::json!({
            "content": [
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second"}
            ]
        }));
        assert_eq!(text, "first\nsecond");
        assert!(!text.contains("\\n"));
    }

    #[derive(Clone, Default)]
    pub(super) struct RpcOutput(Arc<Mutex<Vec<u8>>>);

    impl Write for RpcOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl RpcOutput {
        pub(super) fn messages(&self) -> Vec<serde_json::Value> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        pub(super) async fn wait_for(
            &self,
            predicate: impl Fn(&serde_json::Value) -> bool,
        ) -> serde_json::Value {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if let Some(message) = self.messages().into_iter().find(&predicate) {
                        return message;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("RPC message not received")
        }
    }

    pub(super) async fn rpc_test_harness(
        text: &str,
        tokens_per_second: f64,
    ) -> (AgentHarness, Arc<rpi_ai::providers::faux::FauxProvider>) {
        let provider = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new()
                .with_text(text)
                .with_tokens_per_second(tokens_per_second),
        );
        let options = rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider.clone()],
            ..Default::default()
        };
        (AgentHarness::create(options).await.unwrap(), provider)
    }

    pub(super) fn start_test_rpc(
        harness: AgentHarness,
        ui: rpi_extensions::UiDialogMailbox,
    ) -> (
        tokio::io::DuplexStream,
        RpcOutput,
        tokio::task::JoinHandle<i32>,
    ) {
        start_test_rpc_with_lifecycle(harness, ui, None)
    }

    pub(super) fn start_test_rpc_with_lifecycle(
        harness: AgentHarness,
        ui: rpi_extensions::UiDialogMailbox,
        extension_session: Option<crate::session::ExtensionSessionCell>,
    ) -> (
        tokio::io::DuplexStream,
        RpcOutput,
        tokio::task::JoinHandle<i32>,
    ) {
        start_test_rpc_with_execution(harness, ui, extension_session, true)
    }

    pub(super) fn start_test_rpc_with_execution(
        harness: AgentHarness,
        ui: rpi_extensions::UiDialogMailbox,
        extension_session: Option<crate::session::ExtensionSessionCell>,
        correlated_execution: bool,
    ) -> (
        tokio::io::DuplexStream,
        RpcOutput,
        tokio::task::JoinHandle<i32>,
    ) {
        let (client, input) = tokio::io::duplex(4096);
        let output = RpcOutput::default();
        let captured = output.clone();
        let task = tokio::spawn(async move {
            rpc_with_native_durable_io(
                &harness,
                None,
                vec![],
                RpcOptions {
                    ui_dialog: ui,
                    oauth_snapshot: None,
                    extension_session,
                    message_updates: crate::args::RpcMessageUpdates::default(),
                    native_durable: false,
                    home: crate::config::AgentHome::process(),
                    reload: None,
                },
                correlated_execution,
                RpcLifetime::default(),
                tokio::io::BufReader::new(input),
                captured,
            )
            .await
        });
        (client, output, task)
    }

    #[tokio::test]
    async fn rpc_abort_does_not_block_a_synchronous_provider_callback() {
        use rpi_harness::{execution::ExecutionRequest, session::types::QueueKind};
        use tokio_util::sync::CancellationToken;

        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let lane = harness.lane("main");
        let cancel = CancellationToken::new();
        let _admitted = harness
            .admit_streaming_prompt(
                UserMessage::new("prompt", 0).into(),
                QueueKind::Steer,
                &cancel,
            )
            .await
            .unwrap();
        lane.steer(UserMessage::new("queued", 1).into())
            .await
            .unwrap();
        let request = ExecutionRequest::autonomous();
        let (reply, callback) = tokio::sync::oneshot::channel::<()>();
        let mut run = Box::pin(rpc_run_cancellable(
            &harness,
            &lane,
            cancel.clone(),
            &request,
            async { callback.await.map_err(|e| e.to_string()) },
        ));
        assert!(futures::poll!(&mut run).is_pending());

        // The RPC reader signals cancellation and takes the message gate. On
        // this single-thread runtime the actual reclaim cannot run until we yield.
        cancel.cancel();
        let mut reader = lane.abort();
        assert!(futures::poll!(&mut reader).is_pending());
        assert!(futures::poll!(&mut run).is_pending());
        assert_eq!(reader.await.unwrap().steer.len(), 1);

        // A synchronous AfterProviderResponse callback cannot return to the
        // run's poll until the host has appended its goal-state entry.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            harness.append_custom_entry("goal-state", None),
        )
        .await
        .expect("abort queued ahead of the callback must make independent progress")
        .unwrap();
        reply.send(()).unwrap();
        let (_, reclaimed) = run.await.unwrap();
        assert!(reclaimed.unwrap().steer.is_empty());
        assert!(lane.queued_messages().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rpc_get_messages_preserves_validated_fields_and_wire_errors() {
        use tokio::io::AsyncWriteExt;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let view = harness.view();
        for text in ["first", "second"] {
            view.append_message(rpi_ai::UserMessage::new(text, 0).into())
                .await
                .unwrap();
        }
        let leaf = view.get_leaf_id().await.unwrap().unwrap();
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        let mut input = String::new();
        for (id, parameters) in [
            (
                1,
                serde_json::json!({"limit": 1, "beforeId": leaf, "includeParentIds": true}),
            ),
            (2, serde_json::json!({"limit": "1"})),
            (3, serde_json::json!({"includeParentIds": null})),
        ] {
            let mut frame = parameters;
            frame["type"] = serde_json::json!("get_messages");
            frame["id"] = serde_json::json!(id);
            input.push_str(&format!("{frame}\n"));
        }
        client.write_all(input.as_bytes()).await.unwrap();
        let page = output.wait_for(|frame| frame["id"] == 1).await;
        assert_eq!(page["success"], true);
        assert_eq!(page["data"]["limit"], 1);
        assert_eq!(page["data"]["beforeId"], leaf);
        assert_eq!(page["data"]["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            page["data"]["messages"][0].get("parentId"),
            Some(&serde_json::Value::Null)
        );
        let bad_limit = output.wait_for(|frame| frame["id"] == 2).await;
        assert_eq!(bad_limit["error"], "invalid command payload");
        let bad_flag = output.wait_for(|frame| frame["id"] == 3).await;
        assert_eq!(bad_flag["error"], "includeParentIds must be a boolean");
        drop(client);
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_paginated_user_summaries_and_context_windows_are_read_only() {
        use tokio::io::AsyncWriteExt;
        let (harness, _unused_provider) = rpc_test_harness("must not be called", 0.0).await;
        let view = harness.view();
        for index in 0..23 {
            view.append_message(
                rpi_ai::UserMessage::new(format!("Question {index}"), index).into(),
            )
            .await
            .unwrap();
        }
        let pinned = view.get_leaf_id().await.unwrap();
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        let ready = output.wait_for(|frame| frame["type"] == "ready").await;
        for command in ["get_message_summaries", "get_message_window"] {
            assert!(ready["supportedCommands"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(command)));
        }
        client
            .write_all(b"{\"type\":\"get_message_summaries\",\"id\":1,\"limit\":10}\n")
            .await
            .unwrap();
        let first = output.wait_for(|frame| frame["id"] == 1).await;
        assert_eq!(first["success"], true);
        assert_eq!(first["data"]["messages"][0]["preview"], "Question 13");
        assert_eq!(first["data"]["messages"].as_array().unwrap().len(), 10);
        for (id, command, cursor, value) in [
            (
                2,
                "get_message_summaries",
                "beforeId",
                first["data"]["nextBeforeId"].clone(),
            ),
            (
                3,
                "get_message_window",
                "anchorId",
                first["data"]["firstId"].clone(),
            ),
        ] {
            let mut request = serde_json::json!({"id":id,"type":command,"limit":4,"leafId":pinned});
            request[cursor] = value;
            if id == 3 {
                request["includeParentIds"] = serde_json::json!(true);
            }
            client
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let page = output.wait_for(|frame| frame["id"] == id).await;
            assert_eq!(page["success"], true);
            assert_eq!(page["data"]["messages"].as_array().unwrap().len(), 4);
            assert_eq!(page["data"]["leafId"], serde_json::json!(pinned));
        }
        let context = output.wait_for(|frame| frame["id"] == 3).await;
        // The window carries the same branch metadata as `get_messages`: a
        // client re-editing a prompt rewinds to its parent, so every message
        // reports one (an anchored window need not contain the branch root).
        let anchored = context["data"]["messages"].as_array().unwrap();
        assert!(anchored
            .iter()
            .all(|message| message.get("parentId").is_some()));
        assert!(anchored
            .iter()
            .any(|message| message["parentId"].is_string()));
        assert_eq!(ready["semantics"]["transcriptParentIds"], true);
        for (id, cursor, key) in [
            (4, "beforeId", "nextBeforeId"),
            (5, "afterId", "nextAfterId"),
        ] {
            let mut request =
                serde_json::json!({"type":"get_message_window", "id":id,"leafId":pinned,"limit":4});
            request[cursor] = context["data"][key].clone();
            client
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let response = output.wait_for(|frame| frame["id"] == id).await;
            assert_eq!(response["success"], true);
            let rows = response["data"]["messages"].as_array().unwrap();
            assert_eq!(rows.len(), 4);
            assert!(rows.iter().all(|row| row.get("parentId").is_none()));
        }
        client
            .write_all(b"{\"type\":\"stop\",\"id\":6}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
        assert_eq!(view.get_leaf_id().await.unwrap(), pinned);
        assert!(!output
            .messages()
            .iter()
            .any(|frame| frame["type"] == "agent_start"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_eof_waits_for_accepted_prompt() {
        use tokio::io::AsyncWriteExt;
        let (harness, _) = rpc_test_harness("completed", 100.0).await;
        let ui = rpi_extensions::UiDialogMailbox::new();
        let (mut client, output, task) = start_test_rpc(harness, ui.clone());
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let response = output
            .messages()
            .into_iter()
            .find(|m| m["id"] == 1)
            .unwrap();
        assert_eq!(response["command"], "prompt");
        assert_eq!(response["data"]["accepted"], true);
        assert!(output.messages().iter().any(|message| {
            message["type"] == "agent_settled" && message["outcome"] == "completed"
        }));
        assert!(!ui.is_attached());
    }

    /// An extension-session cell whose handlers record every session lifecycle
    /// tag the host dispatches, so RPC tests can assert the actual fan-out.
    fn lifecycle_probe_session() -> (
        crate::session::ExtensionSessionCell,
        Arc<std::sync::Mutex<Vec<rpi_plugin_sdk::EventTag>>>,
    ) {
        extern "C" fn record(
            event: rpi_plugin_sdk::StablePluginEvent,
            user_data: *mut std::ffi::c_void,
        ) -> i32 {
            // SAFETY: `user_data` is the live `Mutex<Vec<EventTag>>` below, kept
            // alive by the caller for the whole dispatch.
            let log =
                unsafe { &*(user_data as *const std::sync::Mutex<Vec<rpi_plugin_sdk::EventTag>>) };
            log.lock().unwrap().push(event.tag);
            rpi_plugin_sdk::EVENT_HANDLER_CONTINUE
        }

        let log: Arc<std::sync::Mutex<Vec<rpi_plugin_sdk::EventTag>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = rpi_extensions::ExtensionRegistry::new();
        for tag in [
            rpi_plugin_sdk::EventTag::SessionBeforeTree,
            rpi_plugin_sdk::EventTag::SessionTree,
            rpi_plugin_sdk::EventTag::SessionBeforeCompact,
            rpi_plugin_sdk::EventTag::SessionCompact,
        ] {
            registry.register_event_handler(
                "lifecycle-probe".to_string(),
                tag,
                record,
                Arc::as_ptr(&log) as *mut std::ffi::c_void,
            );
        }
        let session = rpi_extensions::ExtensionSession::from_parts(
            Arc::new(registry.snapshot()),
            Arc::new(rpi_extensions::PluginKeepalive::new(Vec::new(), None)),
            Vec::new(),
            None,
        );
        (Arc::new(std::sync::Mutex::new(session)), Arc::clone(&log))
    }

    /// The RPC `navigate` command dispatches `SessionBeforeTree` before the lane
    /// call and `SessionTree` after a completed navigation, through the live
    /// extension-session cell (so a `/reload`-swapped session is used).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_navigate_dispatches_session_tree_lifecycle_events() {
        use tokio::io::AsyncWriteExt;

        let (cell, log) = lifecycle_probe_session();
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let (mut client, output, task) = start_test_rpc_with_lifecycle(
            harness,
            rpi_extensions::UiDialogMailbox::new(),
            Some(cell),
        );
        client
            .write_all(
                br#"{"type":"append_entry","id":1,"customType":"lifecycle-probe","data":{"n":1}}
"#,
            )
            .await
            .unwrap();
        let committed = output
            .wait_for(|message| {
                message["type"] == "session_entry_committed"
                    && message["customType"] == "lifecycle-probe"
            })
            .await;
        let leaf = committed["entryId"].as_str().unwrap().to_string();
        assert!(log.lock().unwrap().is_empty());

        client
            .write_all(
                format!("{{\"type\":\"navigate\",\"id\":2,\"targetId\":\"{leaf}\"}}\n").as_bytes(),
            )
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 2).await;
        assert_eq!(response["command"], "navigate");
        assert_eq!(response["status"], "ok", "{response}");
        assert_eq!(response["data"]["outcome"], "completed", "{response}");
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                rpi_plugin_sdk::EventTag::SessionBeforeTree,
                rpi_plugin_sdk::EventTag::SessionTree,
            ]
        );

        client
            .write_all(b"{\"type\":\"stop\",\"id\":3}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    /// A compact that declines (nothing to compact) still runs the pre-event but
    /// must not report `SessionCompact`: no branch entry changed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_declined_compaction_skips_session_compact() {
        let (cell, log) = lifecycle_probe_session();
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let output = RpcOutput::default();
        let code = rpc_with_io_and_lifecycle(
            &harness,
            None,
            vec![],
            rpi_extensions::UiDialogMailbox::new(),
            None,
            Some(cell),
            crate::args::RpcMessageUpdates::default(),
            tokio::io::BufReader::new(&b"{\"type\":\"compact\",\"id\":1}\n"[..]),
            output.clone(),
        )
        .await;
        assert_eq!(code, 0);
        let settled = output
            .messages()
            .into_iter()
            .find(|message| message["type"] == "agent_settled")
            .unwrap();
        assert_eq!(settled["outcome"], "declined");
        assert_eq!(
            *log.lock().unwrap(),
            vec![rpi_plugin_sdk::EventTag::SessionBeforeCompact]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_append_entry_publishes_generic_commit_event() {
        use tokio::io::AsyncWriteExt;
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        client
            .write_all(
                br#"{"type":"append_entry","id":1,"customType":"durable-state","data":{"revision":1}}
"#,
            )
            .await
            .unwrap();

        let event = output
            .wait_for(|message| message["type"] == "session_entry_committed")
            .await;
        assert_eq!(event["customType"], "durable-state");
        assert_eq!(event["entryType"], "custom");
        assert_eq!(event["lane"], "main");
        assert!(event["entryId"].as_str().is_some());

        client
            .write_all(
                br#"{"type":"stop","id":2}
"#,
            )
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_compaction_settings_change_is_live_and_persisted() {
        use tokio::io::AsyncWriteExt;
        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os(crate::config::CONFIG_DIR_ENV);
        std::env::set_var(crate::config::CONFIG_DIR_ENV, tmp.path());
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        // The ready frame advertises the static capability metadata alongside
        // the live values the Web Settings UI reads on attach.
        let ready = output.wait_for(|message| message["type"] == "ready").await;
        assert_eq!(
            ready["compactionSettings"]["command"],
            "set_compaction_settings"
        );
        assert_eq!(
            ready["compactionSettings"]["field"],
            "compaction.reserveTokens"
        );
        assert_eq!(ready["compactionSettings"]["scope"], "base");
        assert_eq!(ready["compactionSettings"]["enabled"], true);
        assert_eq!(ready["compactionSettings"]["reserveTokens"], 16_384);
        assert_eq!(
            ready["compactionSettings"]["effectiveReserveTokens"],
            16_384
        );
        client
            .write_all(
                b"{\"type\":\"set_compaction_settings\",\"id\":1,\"enabled\":false,\"reserveTokens\":24000,\"keepRecentTokens\":12000}\n",
            )
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 1).await;
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["data"]["enabled"], false);
        assert_eq!(response["data"]["reserveTokens"], 24_000);
        assert_eq!(response["data"]["keepRecentTokens"], 12_000);
        let persisted: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["compaction"]["enabled"], false);
        assert_eq!(persisted["compaction"]["reserveTokens"], 24_000);
        client
            .write_all(b"{\"type\":\"get_compaction_settings\",\"id\":2}\n")
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 2).await;
        assert_eq!(response["data"]["reserveTokens"], 24_000);
        assert_eq!(response["data"]["enabled"], false);
        // A below-minimum reserveTokens leaves no summary budget and is rejected
        // before touching the live settings or the file on disk.
        client
            .write_all(
                b"{\"type\":\"set_compaction_settings\",\"id\":3,\"enabled\":true,\"reserveTokens\":1}\n",
            )
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 3).await;
        assert_eq!(response["success"], false, "{response}");
        client
            .write_all(b"{\"type\":\"get_compaction_settings\",\"id\":4}\n")
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 4).await;
        assert_eq!(response["data"]["reserveTokens"], 24_000);
        assert_eq!(response["data"]["enabled"], false);
        client
            .write_all(b"{\"type\":\"stop\",\"id\":5}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
        match prev {
            Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
            None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_compaction_settings_keep_model_override_precedence() {
        use tokio::io::AsyncWriteExt;
        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os(crate::config::CONFIG_DIR_ENV);
        std::env::set_var(crate::config::CONFIG_DIR_ENV, tmp.path());
        let settings_path = tmp.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"compaction":{"modelOverrides":{"faux/faux-1":{"reserveTokens":4000,"keepRecentTokens":2000}}}}"#,
        )
        .unwrap();
        let (harness, provider) = rpc_test_harness("unused", 0.0).await;
        let model = provider.default_model().clone();
        harness.set_compaction_model_overrides(
            crate::settings::load_settings()
                .unwrap()
                .compaction_model_overrides(),
        );
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        let ready = output.wait_for(|message| message["type"] == "ready").await;
        assert_eq!(ready["compactionSettings"]["reserveTokens"], 16_384);
        assert_eq!(ready["compactionSettings"]["effectiveReserveTokens"], 4_000);
        assert_eq!(
            ready["compactionSettings"]["effectiveKeepRecentTokens"],
            2_000
        );
        client
            .write_all(
                b"{\"type\":\"set_compaction_settings\",\"id\":1,\"enabled\":true,\"reserveTokens\":24000}\n",
            )
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 1).await;
        assert_eq!(response["success"], true, "{response}");
        // SET, GET and ready agree: base reserve changed, effective stays overridden.
        assert_eq!(response["data"]["reserveTokens"], 24_000);
        assert_eq!(response["data"]["keepRecentTokens"], 20_000);
        assert_eq!(response["data"]["effectiveReserveTokens"], 4_000);
        assert_eq!(response["data"]["effectiveKeepRecentTokens"], 2_000);
        client
            .write_all(b"{\"type\":\"get_compaction_settings\",\"id\":2}\n")
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 2).await;
        assert_eq!(response["data"]["reserveTokens"], 24_000);
        assert_eq!(response["data"]["effectiveReserveTokens"], 4_000);
        // Editing the base must not promote the override into a global default.
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(raw["compaction"]["reserveTokens"], 24_000);
        assert_eq!(
            raw["compaction"]["modelOverrides"][&format!("{}/{}", model.provider, model.id)]
                ["reserveTokens"],
            4_000
        );
        client
            .write_all(b"{\"type\":\"stop\",\"id\":3}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
        match prev {
            Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
            None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_compaction_settings_denied_for_exact_resource_owner() {
        use tokio::io::AsyncWriteExt;
        let _guard = crate::config::test_support::env_lock().lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os(crate::config::CONFIG_DIR_ENV);
        std::env::set_var(crate::config::CONFIG_DIR_ENV, tmp.path());
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        harness.seal_resources(vec![]).unwrap();
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        let ready = output.wait_for(|message| message["type"] == "ready").await;
        assert!(!ready["supportedCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command == "set_compaction_settings"));
        assert!(!ready["supportedCommands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command == "set_model_defaults"));
        assert_eq!(ready["compactionSettings"]["scope"], "owner-managed");
        client
            .write_all(
                b"{\"type\":\"set_compaction_settings\",\"id\":1,\"enabled\":false,\"reserveTokens\":24000}\n",
            )
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 1).await;
        assert_eq!(response["success"], false, "{response}");
        assert!(!tmp.path().join("settings.json").exists());
        client
            .write_all(b"{\"type\":\"get_compaction_settings\",\"id\":2}\n")
            .await
            .unwrap();
        let response = output.wait_for(|message| message["id"] == 2).await;
        assert_eq!(response["data"]["reserveTokens"], 16_384);
        assert_eq!(response["data"]["enabled"], true);
        client
            .write_all(b"{\"type\":\"stop\",\"id\":3}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
        match prev {
            Some(value) => std::env::set_var(crate::config::CONFIG_DIR_ENV, value),
            None => std::env::remove_var(crate::config::CONFIG_DIR_ENV),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_prompt_publishes_committed_message_event() {
        use tokio::io::AsyncWriteExt;
        let (harness, _) = rpc_test_harness("completed", 0.0).await;
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n")
            .await
            .unwrap();
        let event = output
            .wait_for(|message| {
                message["type"] == "session_entry_committed" && message["entryType"] == "message"
            })
            .await;
        assert_eq!(event["lane"], "main");
        assert!(event["entryId"].as_str().is_some());
        output
            .wait_for(|message| message["type"] == "agent_settled")
            .await;
        client
            .write_all(b"{\"type\":\"stop\",\"id\":2}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    /// The turn settles after the steer was received but before the run slot is locked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_require_active_steer_is_refused_when_the_run_ends_before_the_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;
        #[derive(Default)]
        struct EndBarrier {
            seen: AtomicBool,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl rpi_agent::AgentEmitter for EndBarrier {
            fn emit(
                &self,
                event: rpi_agent::AgentEvent,
            ) -> futures::future::BoxFuture<'static, ()> {
                if matches!(event, rpi_agent::AgentEvent::AgentEnd { .. })
                    && !self.seen.swap(true, Ordering::SeqCst)
                {
                    self.entered.notify_one();
                    let release = self.release.clone();
                    return Box::pin(async move { release.notified().await });
                }
                Box::pin(async {})
            }
        }
        let provider = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new()
                .with_text("first")
                .with_text("extra"),
        );
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
        let barrier = Arc::new(EndBarrier::default());
        harness
            .set_agent_emitter(Some(barrier.clone()))
            .await
            .unwrap();
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *steer_gap_test::GAP.lock().unwrap() = Some((entered.clone(), release.clone()));
        let (mut client, output, task) =
            start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":\"first\",\"message\":\"first\",\"streamingBehavior\":\"followUp\"}\n")
            .await
            .unwrap();
        output
            .wait_for(|f| f["type"] == "response" && f["id"] == "first")
            .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            barrier.entered.notified(),
        )
        .await
        .unwrap();
        // The run is still active: the steer arrives, and waits in the gap before the lock.
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":\"steer-gap\",\"message\":\"late\",\"streamingBehavior\":\"steer\",\"requireActive\":true}\n")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
            .await
            .unwrap();
        barrier.release.notify_one();
        output.wait_for(|f| f["type"] == "agent_settled").await;
        release.notify_one();
        let reply = output
            .wait_for(|f| f["type"] == "response" && f["id"] == "steer-gap")
            .await;
        assert_eq!(reply["status"], "error", "{reply}");
        assert!(
            reply["error"].as_str().unwrap().contains("no active run"),
            "{reply}"
        );
        client
            .write_all(b"{\"type\":\"stop\",\"id\":\"s\"}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    /// A steer marked `requireActive` is refused, and starts no run, once the turn ended.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_require_active_steer_is_refused_when_idle() {
        use tokio::io::AsyncWriteExt;
        let provider = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new().with_text("reply"),
        );
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
        let (mut client, output, task) =
            start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
        output.wait_for(|frame| frame["type"] == "ready").await;
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":\"late\",\"message\":\"late\",\"streamingBehavior\":\"steer\",\"requireActive\":true}\n")
            .await
            .unwrap();
        let reply = output
            .wait_for(|frame| frame["type"] == "response" && frame["id"] == "late")
            .await;
        assert_eq!(reply["status"], "error", "{reply}");
        assert!(
            reply["error"].as_str().unwrap().contains("no active run"),
            "{reply}"
        );
        client
            .write_all(b"{\"type\":\"stop\",\"id\":\"s\"}\n")
            .await
            .unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_streaming_prompt_continues_after_agent_end() {
        rpc_streaming_prompt_at_attempt_boundary(false, false, "followUp", false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_stop_preserves_streaming_prompt_queued_at_agent_end() {
        rpc_streaming_prompt_at_attempt_boundary(true, false, "followUp", false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_streaming_prompt_continues_after_autonomous_agent_end() {
        rpc_streaming_prompt_at_attempt_boundary(false, true, "followUp", false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_ordinary_steer_continues_after_agent_end() {
        rpc_streaming_prompt_at_attempt_boundary(false, false, "steer", false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_require_active_steer_cannot_continue_after_agent_end() {
        rpc_streaming_prompt_at_attempt_boundary(false, false, "steer", true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_require_active_steer_queues_during_an_attempt() {
        rpc_streaming_prompt_at_attempt_boundary(false, false, "steer", true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_active_only_steer_expires_when_the_attempt_stops() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;

        #[derive(Default)]
        struct AttemptBarrier {
            seen: AtomicBool,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl rpi_agent::AgentEmitter for AttemptBarrier {
            fn emit(
                &self,
                event: rpi_agent::AgentEvent,
            ) -> futures::future::BoxFuture<'static, ()> {
                let at_boundary = matches!(event, rpi_agent::AgentEvent::TurnEnd { .. });
                if at_boundary && !self.seen.swap(true, Ordering::SeqCst) {
                    self.entered.notify_one();
                    let release = self.release.clone();
                    return Box::pin(async move { release.notified().await });
                }
                Box::pin(async {})
            }
        }

        let provider = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new()
                .with_text("first reply")
                .with_text("second reply"),
        );
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
        let barrier = Arc::new(AttemptBarrier::default());
        harness
            .set_agent_emitter(Some(barrier.clone()))
            .await
            .unwrap();
        let (mut client, output, task) =
            start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
        client.write_all(b"{\"type\":\"prompt\",\"id\":\"first\",\"message\":\"first\",\"streamingBehavior\":\"followUp\"}\n").await.unwrap();
        let first = output
            .wait_for(|frame| frame["type"] == "response" && frame["id"] == "first")
            .await;
        assert_eq!(first["success"], true);
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            barrier.entered.notified(),
        )
        .await
        .unwrap();
        harness.request_stop_round();
        let late_prompt = serde_json::json!({
            "type": "prompt",
            "id": "late",
            "message": "late",
            "streamingBehavior": "steer",
            "requireActive": true,
        });
        client
            .write_all(format!("{late_prompt}\n").as_bytes())
            .await
            .unwrap();
        let reply = output
            .wait_for(|frame| frame["type"] == "response" && frame["id"] == "late")
            .await;
        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(reply["data"]["disposition"], "queued");
        let entry_id = reply["data"]["entryId"].as_str().unwrap();
        barrier.release.notify_one();
        output
            .wait_for(|frame| frame["type"] == "agent_settled" && frame["requestId"] == "first")
            .await;
        assert_eq!(provider.state().call_count.load(Ordering::SeqCst), 1);
        let lane = harness.lane("main");
        assert!(lane.queued_messages().await.unwrap().steering.is_empty());
        let queue = rpc_get_queue(
            &lane,
            &harness,
            &serde_json::json!({"includeCompleted":true}),
        )
        .await
        .unwrap();
        let expired = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["entryId"] == entry_id)
            .unwrap();
        assert_eq!(expired["status"], "cancelled", "{expired}");
        assert!(expired["completedSeq"].is_number(), "{expired}");
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":\"next\",\"message\":\"new explicit run\"}\n")
            .await
            .unwrap();
        output
            .wait_for(|frame| frame["type"] == "agent_settled" && frame["requestId"] == "next")
            .await;
        let entries = harness
            .session()
            .find_entries_on_branch(&Default::default(), &Default::default())
            .await
            .unwrap();
        assert!(!entries.iter().any(|entry| entry.base().id == entry_id));
        assert_eq!(provider.state().call_count.load(Ordering::SeqCst), 2);
        client.write_all(b"{\"type\":\"stop\"}\n").await.unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    async fn rpc_streaming_prompt_at_attempt_boundary(
        stop: bool,
        autonomous: bool,
        behavior: &str,
        require_active: bool,
        at_start: bool,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::AsyncWriteExt;

        #[derive(Default)]
        struct AttemptBarrier {
            at_start: bool,
            seen: AtomicBool,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl rpi_agent::AgentEmitter for AttemptBarrier {
            fn emit(
                &self,
                event: rpi_agent::AgentEvent,
            ) -> futures::future::BoxFuture<'static, ()> {
                let at_boundary = if self.at_start {
                    matches!(event, rpi_agent::AgentEvent::AgentStart)
                } else {
                    matches!(event, rpi_agent::AgentEvent::AgentEnd { .. })
                };
                if at_boundary && !self.seen.swap(true, Ordering::SeqCst) {
                    self.entered.notify_one();
                    let release = self.release.clone();
                    return Box::pin(async move { release.notified().await });
                }
                Box::pin(async {})
            }
        }

        let provider = rpi_ai::providers::faux::FauxProvider::new(
            rpi_ai::providers::faux::FauxScript::new()
                .with_text("first reply")
                .with_text("second reply"),
        );
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
        let barrier = Arc::new(AttemptBarrier {
            at_start,
            ..Default::default()
        });
        harness
            .set_agent_emitter(Some(barrier.clone()))
            .await
            .unwrap();
        let (mut client, output, task) =
            start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
        let first_run = if autonomous {
            output.wait_for(|frame| frame["type"] == "ready").await;
            let lane = harness.lane("main");
            Some(tokio::spawn(async move {
                lane.prompt_text("autonomous", vec![]).await.unwrap()
            }))
        } else {
            client.write_all(b"{\"type\":\"prompt\",\"id\":\"first\",\"message\":\"first\",\"streamingBehavior\":\"followUp\"}\n").await.unwrap();
            let reply = output
                .wait_for(|frame| frame["type"] == "response" && frame["id"] == "first")
                .await;
            assert_eq!(reply["data"]["disposition"], "started");
            None
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            barrier.entered.notified(),
        )
        .await
        .unwrap();
        let late_prompt = serde_json::json!({
            "type": "prompt",
            "id": "late",
            "message": "late",
            "streamingBehavior": behavior,
            "requireActive": require_active,
        });
        client
            .write_all(format!("{late_prompt}\n").as_bytes())
            .await
            .unwrap();
        let reply = output
            .wait_for(|frame| frame["type"] == "response" && frame["id"] == "late")
            .await;
        let rejected = require_active && !at_start;
        let entry_id = if rejected {
            assert_eq!(reply["success"], false, "{reply}");
            assert!(reply["error"]
                .as_str()
                .unwrap()
                .contains("no active run to steer"));
            None
        } else {
            assert_eq!(reply["data"]["disposition"], "queued");
            Some(reply["data"]["entryId"].as_str().unwrap())
        };
        if stop {
            client
                .write_all(b"{\"type\":\"stop_run\",\"id\":\"stop\"}\n")
                .await
                .unwrap();
            let stopped = output
                .wait_for(|frame| frame["type"] == "response" && frame["id"] == "stop")
                .await;
            assert_eq!(stopped["data"]["stopped"], true);
        }
        barrier.release.notify_one();
        let settlement = if let Some(first_run) = first_run {
            let original = first_run.await.unwrap();
            let continuation = output
                .wait_for(|frame| {
                    frame["type"] == "agent_settled" && frame["runId"] != original.run_id
                })
                .await;
            assert!(continuation["requestId"].is_null());
            continuation
        } else {
            let settlement = output
                .wait_for(|frame| frame["type"] == "agent_settled")
                .await;
            assert_eq!(settlement["requestId"], "first");
            settlement
        };
        if !stop {
            assert_eq!(settlement["outcome"], "completed");
        }
        let delivered = !stop && !rejected;
        assert_eq!(
            provider.state().call_count.load(Ordering::SeqCst),
            if delivered && !at_start { 2 } else { 1 }
        );
        let entries = harness
            .session()
            .find_entries_on_branch(&Default::default(), &Default::default())
            .await
            .unwrap();
        let late: Vec<_> = entries.iter().filter(|entry| matches!(entry,
            rpi_harness::session::types::Entry::Message(entry)
                if matches!(&entry.message, rpi_agent::AgentMessage::User(message) if message.content.as_text() == Some("late"))
        )).collect();
        assert_eq!(late.len(), usize::from(delivered));
        if let Some(entry) = late.first() {
            assert_eq!(Some(entry.base().id.as_str()), entry_id);
        }
        let reply = rpc_get_queue(
            &harness.lane("main"),
            &harness,
            &serde_json::json!({"includeCompleted":true}),
        )
        .await
        .unwrap();
        let items = reply["items"].as_array().unwrap();
        if let Some(entry_id) = entry_id {
            assert!(items.iter().any(|item| item["entryId"] == entry_id
                && item["status"] == if delivered { "consumed" } else { "queued" }));
        } else {
            assert!(
                items.is_empty(),
                "a rejected steer must not persist a queued message"
            );
        }
        assert_eq!(
            output
                .messages()
                .iter()
                .filter(|frame| frame["type"] == "agent_settled")
                .count(),
            if autonomous { 2 } else { 1 }
        );
        client.write_all(b"{\"type\":\"stop\"}\n").await.unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn rpc_stop_flushes_all_accepted_entry_invalidations() {
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let output = RpcOutput::default();
        let mut input = String::new();
        for id in 1..=4 {
            input.push_str(&format!(
                "{{\"type\":\"append_entry\",\"id\":{id},\"customType\":\"durable-state\"}}\n"
            ));
        }
        input.push_str("{\"type\":\"stop\",\"id\":5}\n");
        let result = rpc_with_io(
            &harness,
            None,
            vec![],
            rpi_extensions::UiDialogMailbox::new(),
            None,
            crate::args::RpcMessageUpdates::default(),
            tokio::io::BufReader::new(input.as_bytes()),
            output.clone(),
        )
        .await;
        assert_eq!(result, 0);
        let messages = output.messages();
        let commits: std::collections::HashSet<_> = messages
            .iter()
            .filter(|m| m["type"] == "session_entry_committed")
            .map(|m| m["entryId"].as_str().unwrap())
            .collect();
        assert_eq!(
            commits.len(),
            4,
            "stop must flush every committed entry: {messages:?}"
        );
    }

    #[tokio::test]
    async fn rpc_eof_flushes_queued_entry_invalidations() {
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let output = RpcOutput::default();
        let input = b"{\"type\":\"append_entry\",\"id\":1,\"customType\":\"durable-state\",\"data\":{\"revision\":1}}\n";
        let result = rpc_with_io(
            &harness,
            None,
            vec![],
            rpi_extensions::UiDialogMailbox::new(),
            None,
            crate::args::RpcMessageUpdates::default(),
            tokio::io::BufReader::new(&input[..]),
            output.clone(),
        )
        .await;
        assert_eq!(result, 0);
        let messages = output.messages();
        assert!(
            messages
                .iter()
                .any(|m| m["type"] == "response" && m["id"] == 1 && m["success"] == true),
            "append succeeded: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m["type"] == "session_entry_committed"),
            "EOF must flush the queued commit event: {messages:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_compaction_settlement_identifies_its_durable_operation() {
        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let output = RpcOutput::default();
        let code = rpc_with_io(
            &harness,
            None,
            vec![],
            rpi_extensions::UiDialogMailbox::new(),
            None,
            crate::args::RpcMessageUpdates::default(),
            tokio::io::BufReader::new(&b"{\"type\":\"compact\",\"id\":1}\n"[..]),
            output.clone(),
        )
        .await;
        assert_eq!(code, 0);
        let messages = output.messages();
        let settled = messages
            .iter()
            .find(|message| message["type"] == "agent_settled")
            .unwrap();
        assert_eq!(settled["outcome"], "declined");
        let run_id = settled["runId"]
            .as_str()
            .expect("compaction settlement needs its durable run id");
        let records = harness
            .session()
            .find_records(&Default::default())
            .await
            .unwrap();
        assert!(records.iter().any(|record| matches!(record,
            rpi_harness::session::types::LaneRecord::OperationFinished(finished)
                if finished.run_id == run_id)));
    }

    #[test]
    fn stdio_controller_lifetime_requires_an_opt_in() {
        use std::ffi::OsStr;

        assert!(!RpcLifetime::stdio(None).cancel_on_eof);
        for value in ["", "0", "false"] {
            let ctl = RpcController::new(Some(OsStr::new(value)));
            assert!(!RpcLifetime::stdio(Some(&ctl)).cancel_on_eof);
        }
        let ctl = RpcController::new(Some(OsStr::new("1")));
        assert!(RpcLifetime::stdio(Some(&ctl)).cancel_on_eof);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_eof_cancels_accepted_controller_prompt() {
        use tokio::io::AsyncWriteExt;

        let controller = RpcController::new(Some(std::ffi::OsStr::new("1")));
        let (harness, provider) = rpc_test_harness(&"word ".repeat(3000), 50.0).await;
        let lifetime = RpcLifetime::stdio(Some(&controller));
        let (mut client, input) = tokio::io::duplex(4096);
        let output = RpcOutput::default();
        let captured = output.clone();
        let task = tokio::spawn(async move {
            rpc_with_native_durable_io(
                &harness,
                None,
                vec![],
                RpcOptions {
                    ui_dialog: rpi_extensions::UiDialogMailbox::new(),
                    oauth_snapshot: None,
                    extension_session: None,
                    message_updates: crate::args::RpcMessageUpdates::default(),
                    native_durable: false,
                    home: crate::config::AgentHome::process(),
                    reload: None,
                },
                true,
                lifetime,
                tokio::io::BufReader::new(input),
                captured,
            )
            .await
        });
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n")
            .await
            .unwrap();
        let accepted = output.wait_for(|frame| frame["id"] == 1).await;
        assert_eq!(accepted["data"]["accepted"], true, "{accepted}");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while provider
                .state()
                .call_count
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the accepted prompt must start streaming");
        client.shutdown().await.unwrap();
        let code = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("RPC must settle promptly after EOF")
            .unwrap();
        assert_eq!(code, 0);
        let settled = output
            .wait_for(|frame| frame["type"] == "agent_settled")
            .await;
        assert_eq!(settled["outcome"], "aborted", "{settled}");
    }

    #[tokio::test]
    async fn rpc_eof_drains_queued_final_events() {
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        for _ in 0..100 {
            tx.send(AgentEvent::AgentStart).unwrap();
        }
        tx.send(AgentEvent::AgentEnd { messages: vec![] }).unwrap();
        let output = RpcOutput::default();
        let code = rpc_with_io(
            &harness,
            Some(rx),
            vec![],
            rpi_extensions::UiDialogMailbox::new(),
            None,
            crate::args::RpcMessageUpdates::default(),
            tokio::io::BufReader::new(&b""[..]),
            output.clone(),
        )
        .await;
        assert_eq!(code, 0);
        let messages = output.messages();
        assert_eq!(
            messages.len(),
            102,
            "ready plus every queued event must be flushed"
        );
        assert_eq!(messages.last().unwrap()["type"], "agent_end");
    }

    fn assert_rpc_update_mode(
        messages: &[serde_json::Value],
        mode: crate::args::RpcMessageUpdates,
    ) {
        let updates: Vec<_> = messages
            .iter()
            .filter(|m| {
                matches!(
                    m["eventType"].as_str(),
                    Some("text_delta" | "thinking_delta" | "toolcall_delta")
                )
            })
            .collect();
        assert!(
            !updates.is_empty(),
            "expected streaming deltas: {messages:?}"
        );
        for update in updates {
            let snapshot = mode == crate::args::RpcMessageUpdates::Snapshot;
            assert_eq!(update.get("message").is_some(), snapshot, "{update}");
            assert_eq!(
                update["assistantMessageEvent"].get("partial").is_some(),
                snapshot,
                "{update}"
            );
            assert_eq!(update["eventType"], update["assistantMessageEvent"]["type"]);
            assert_eq!(
                update["contentIndex"],
                update["assistantMessageEvent"]["contentIndex"]
            );
            assert_eq!(update["delta"], update["assistantMessageEvent"]["delta"]);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_selected_updates_survive_prompt_eof_and_stop() {
        use tokio::io::AsyncWriteExt;
        for mode in [
            crate::args::RpcMessageUpdates::CompactDeltas,
            crate::args::RpcMessageUpdates::Snapshot,
        ] {
            for stop in [false, true] {
                let (harness, _) =
                    rpc_test_harness("one two three four five six seven eight", 100.0).await;
                let (emitter, events) = rpi_agent::events::BroadcastEmitter::new(256);
                harness
                    .set_agent_emitter(Some(Arc::new(emitter)))
                    .await
                    .unwrap();
                let (mut client, input) = tokio::io::duplex(4096);
                let output = RpcOutput::default();
                let captured = output.clone();
                let task = tokio::spawn(async move {
                    rpc_with_io(
                        &harness,
                        Some(events),
                        vec![],
                        rpi_extensions::UiDialogMailbox::new(),
                        None,
                        mode,
                        tokio::io::BufReader::new(input),
                        captured,
                    )
                    .await
                });
                let ready = output.wait_for(|m| m["type"] == "ready").await;
                assert_eq!(ready["semantics"]["messageUpdates"], mode.as_str());
                client
                    .write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n")
                    .await
                    .unwrap();
                if stop {
                    output.wait_for(|m| m["eventType"] == "text_delta").await;
                    client
                        .write_all(b"{\"type\":\"stop\",\"id\":2}\n")
                        .await
                        .unwrap();
                } else {
                    client.shutdown().await.unwrap();
                }
                assert_eq!(
                    tokio::time::timeout(std::time::Duration::from_secs(3), task)
                        .await
                        .unwrap()
                        .unwrap(),
                    0
                );
                let messages = output.messages();
                assert_rpc_update_mode(&messages, mode);
                assert!(messages.iter().any(|m| m["type"] == "message_end"));
                assert!(messages.iter().any(|m| m["type"] == "agent_end"));
                assert!(messages.iter().any(|m| m["type"] == "agent_settled"));
                if !stop {
                    assert!(messages
                        .iter()
                        .any(|m| m["type"] == "agent_settled" && m["outcome"] == "completed"));
                }
            }
        }
    }

    #[tokio::test]
    async fn rpc_normal_and_explicit_drain_use_the_same_immutable_writer_mode() {
        for mode in [
            crate::args::RpcMessageUpdates::CompactDeltas,
            crate::args::RpcMessageUpdates::Snapshot,
        ] {
            let output = RpcOutput::default();
            let (writer, task, _) = start_rpc_writer(output.clone(), mode);
            let cloned_writer = writer.clone();
            let mut message = rpi_ai::AssistantMessage::empty(rpi_ai::Api::Faux, "faux", "m", 42);
            message.content = vec![rpi_ai::Content::text("snapshot")];
            let message = Arc::new(message);
            let (tx, mut rx) = tokio::sync::broadcast::channel(16);
            for kind in 0..3 {
                let assistant_message_event = match kind {
                    0 => rpi_ai::AssistantMessageEvent::TextDelta {
                        content_index: 0,
                        delta: "text".into(),
                        partial: message.clone(),
                    },
                    1 => rpi_ai::AssistantMessageEvent::ThinkingDelta {
                        content_index: 1,
                        delta: "thought".into(),
                        partial: message.clone(),
                    },
                    _ => rpi_ai::AssistantMessageEvent::ToolCallDelta {
                        content_index: 2,
                        delta: "{}".into(),
                        partial: message.clone(),
                    },
                };
                let event = AgentEvent::MessageUpdate {
                    message_id: None,
                    message: message.clone(),
                    assistant_message_event: Box::new(assistant_message_event),
                };
                write_agent_event(&writer, &event).await;
                tx.send(event).unwrap();
            }
            drain_rpc_events(&cloned_writer, &mut rx).await;
            drop(cloned_writer);
            drop(writer);
            task.await.unwrap().unwrap();
            let messages = output.messages();
            assert_eq!(messages.len(), 6);
            assert_eq!(messages[..3], messages[3..]);
            assert_rpc_update_mode(&messages, mode);
        }
    }

    #[tokio::test]
    async fn rpc_queued_deltas_are_flushed_on_eof_and_stop_in_selected_mode() {
        for mode in [
            crate::args::RpcMessageUpdates::CompactDeltas,
            crate::args::RpcMessageUpdates::Snapshot,
        ] {
            for input in ["", "{\"type\":\"stop\",\"id\":1}\n"] {
                let harness = AgentHarness::create(Default::default()).await.unwrap();
                let (tx, rx) = tokio::sync::broadcast::channel(256);
                let mut message =
                    rpi_ai::AssistantMessage::empty(rpi_ai::Api::Faux, "faux", "m", 42);
                message.content = vec![rpi_ai::Content::text("snapshot")];
                let message = Arc::new(message);
                for _ in 0..100 {
                    tx.send(AgentEvent::MessageUpdate {
                        message_id: None,
                        message: message.clone(),
                        assistant_message_event: Box::new(
                            rpi_ai::AssistantMessageEvent::TextDelta {
                                content_index: 0,
                                delta: "x".into(),
                                partial: message.clone(),
                            },
                        ),
                    })
                    .unwrap();
                }
                tx.send(AgentEvent::AgentEnd { messages: vec![] }).unwrap();
                let output = RpcOutput::default();
                assert_eq!(
                    rpc_with_io(
                        &harness,
                        Some(rx),
                        vec![],
                        rpi_extensions::UiDialogMailbox::new(),
                        None,
                        mode,
                        tokio::io::BufReader::new(input.as_bytes()),
                        output.clone()
                    )
                    .await,
                    0
                );
                let messages = output.messages();
                assert_eq!(
                    messages
                        .iter()
                        .filter(|m| m["eventType"] == "text_delta")
                        .count(),
                    100
                );
                assert_eq!(
                    messages.iter().find(|m| m["type"] == "ready").unwrap()["semantics"]
                        ["messageUpdates"],
                    mode.as_str()
                );
                assert_rpc_update_mode(&messages, mode);
                assert!(messages.iter().any(|m| m["type"] == "agent_end"));
            }
        }
    }

    struct BackpressuredOutput {
        entered: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<std::sync::atomic::AtomicBool>,
        output: RpcOutput,
    }

    impl Write for BackpressuredOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.entered
                .store(true, std::sync::atomic::Ordering::SeqCst);
            while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            self.output.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_output_backpressure_is_bounded_and_keeps_workers_responsive() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let release = Arc::new(AtomicBool::new(false));
        struct ReleaseOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _release = ReleaseOnDrop(release.clone());
        let entered = Arc::new(AtomicBool::new(false));
        let output = RpcOutput::default();
        let (writer, task, _) = start_rpc_writer(
            BackpressuredOutput {
                entered: entered.clone(),
                release: release.clone(),
                output: output.clone(),
            },
            crate::args::RpcMessageUpdates::default(),
        );
        write_line(&writer, &serde_json::json!({"id": 0})).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let producer_writer = writer.clone();
        let producer = tokio::spawn(async move {
            for id in 1..=100 {
                write_line(&producer_writer, &serde_json::json!({"id": id})).await;
            }
        });
        tokio::time::timeout(
            std::time::Duration::from_millis(150),
            tokio::time::sleep(std::time::Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert!(
            !producer.is_finished(),
            "the bounded queue must apply backpressure"
        );
        release.store(true, Ordering::SeqCst);
        producer.await.unwrap();
        drop(writer);
        task.await.unwrap().unwrap();
        let messages = output.messages();
        assert_eq!(messages.len(), 101);
        for (index, message) in messages.iter().enumerate() {
            assert_eq!(message["id"], index);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_completion_response_follows_final_event_under_backpressure() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (harness, _) = rpc_test_harness("completed", 0.0).await;
        let (emitter, events) = rpi_agent::events::BroadcastEmitter::new(256);
        harness
            .set_agent_emitter(Some(Arc::new(emitter)))
            .await
            .unwrap();
        let output = RpcOutput::default();
        let release = Arc::new(AtomicBool::new(false));
        let release_writer = release.clone();
        let release_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            release_writer.store(true, Ordering::SeqCst);
        });
        let code = rpc_with_io(
            &harness,
            Some(events),
            vec![],
            rpi_extensions::UiDialogMailbox::new(),
            None,
            crate::args::RpcMessageUpdates::default(),
            tokio::io::BufReader::new(
                &b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n"[..],
            ),
            BackpressuredOutput {
                entered: Arc::new(AtomicBool::new(false)),
                release,
                output: output.clone(),
            },
        )
        .await;
        release_thread.join().unwrap();
        assert_eq!(code, 0);
        let messages = output.messages();
        let end = messages
            .iter()
            .position(|message| message["type"] == "agent_end")
            .unwrap();
        let settled = messages
            .iter()
            .position(|message| message["type"] == "agent_settled")
            .unwrap();
        assert!(end < settled);
        let run_id = messages[settled]["runId"].as_str().unwrap();
        assert!(!run_id.is_empty(), "settlement identifies its durable run");
        let records = harness
            .session()
            .find_records(&Default::default())
            .await
            .unwrap();
        assert!(records.iter().any(|record| matches!(record,
            rpi_harness::session::types::LaneRecord::OperationFinished(finished)
                if finished.run_id == run_id)));
        assert!(messages.iter().any(|message| {
            message["type"] == "response" && message["data"]["accepted"] == true
        }));
        assert!(messages.iter().any(|message| {
            message["type"] == "agent_settled" && message["outcome"] == "completed"
        }));
    }

    #[tokio::test]
    async fn rpc_output_failure_closes_without_waiting_for_more_input() {
        struct BrokenOutput;
        impl Write for BrokenOutput {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed client output",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let (_client, input) = tokio::io::duplex(4096);
        let ui = rpi_extensions::UiDialogMailbox::new();
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rpc_with_io(
                &harness,
                None,
                vec![],
                ui.clone(),
                None,
                crate::args::RpcMessageUpdates::default(),
                tokio::io::BufReader::new(input),
                BrokenOutput,
            ),
        )
        .await
        .unwrap();
        assert_eq!(code, 1);
        assert!(!ui.is_attached());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_stop_aborts_and_joins_active_prompt() {
        use tokio::io::AsyncWriteExt;
        let (harness, provider) = rpc_test_harness("still streaming the response", 20.0).await;
        let lane = harness.lane("main");
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while provider
                .state()
                .call_count
                .load(std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        client
            .write_all(b"{\"type\":\"stop\",\"id\":2}\n")
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let messages = output.messages();
        assert!(messages.iter().any(|message| {
            message["type"] == "agent_settled"
                && (message["outcome"] == "aborted" || message["outcome"] == "failed")
        }));
        assert_eq!(
            messages.iter().find(|m| m["id"] == 2).unwrap()["data"]["stopped"],
            true
        );
        assert!(
            lane.abort().await.is_err(),
            "RPC returned with an active lane"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_immediate_stop_cancels_prompt_before_or_after_lane_start() {
        use tokio::io::AsyncWriteExt;
        let (harness, _) = rpc_test_harness("not completed", 20.0).await;
        let lane = harness.lane("main");
        let (mut client, output, task) =
            start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
        client.write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n{\"type\":\"stop\",\"id\":2}\n").await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let messages = output.messages();
        let response = messages
            .iter()
            .find(|message| message["type"] == "response" && message["id"] == 1)
            .expect("the prompt has one correlated admission outcome");
        assert_eq!(
            messages
                .iter()
                .filter(|message| { message["type"] == "response" && message["id"] == 1 })
                .count(),
            1
        );
        if response["success"] == true {
            assert_eq!(response["data"]["accepted"], true);
            assert!(messages.iter().any(|message| {
                message["type"] == "agent_settled"
                    && (message["outcome"] == "aborted" || message["outcome"] == "failed")
            }));
        } else {
            // Stop may cancel the owned preflight BEFORE acceptance. In this
            // case there is no native run to settle, and no user is persisted.
            assert_eq!(
                response["error"].as_str(),
                Some("Operation aborted during prompt validation"),
                "{response}"
            );
            assert!(!messages
                .iter()
                .any(|message| message["type"] == "agent_start"));
        }
        assert!(messages.iter().any(|message| message["type"] == "response"
            && message["id"] == 2
            && message["success"] == true));
        assert!(lane.abort().await.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_notification_follows_ready_and_needs_no_response() {
        use tokio::io::AsyncWriteExt;

        let (harness, _) = rpc_test_harness("unused", 0.0).await;
        let mailbox = rpi_extensions::UiDialogMailbox::new();
        mailbox
            .notify(serde_json::json!({"message":"ready"}))
            .unwrap();
        let (mut client, output, task) = start_test_rpc(harness, mailbox);
        let notice = output
            .wait_for(|line| line["type"] == "extension_ui_request")
            .await;
        assert_eq!(output.messages()[0]["type"], "ready");
        assert_eq!(notice["method"], "notify");
        assert_eq!(notice["message"], "ready");
        assert!(notice.get("notifyType").is_none());
        assert!(uuid::Uuid::parse_str(notice["id"].as_str().unwrap()).is_ok());
        client
            .write_all(b"{\"type\":\"stop\",\"id\":\"stop\"}\n")
            .await
            .unwrap();
        let code = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn rpc_startup_notification_survives_immediate_eof() {
        for _ in 0..32 {
            let (harness, _) = rpc_test_harness("unused", 0.0).await;
            let mailbox = rpi_extensions::UiDialogMailbox::new();
            mailbox
                .notify(serde_json::json!({"message":"queued at startup"}))
                .unwrap();
            let (client, output, task) = start_test_rpc(harness, mailbox);
            drop(client);
            let code = tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(code, 0);
            let frames = output.messages();
            assert_eq!(frames[0]["type"], "ready");
            let notices: Vec<_> = frames
                .iter()
                .filter(|frame| frame["type"] == "extension_ui_request")
                .collect();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0]["message"], "queued at startup");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_dialog_answers_and_ping_are_read_while_prompt_runs() {
        use tokio::io::AsyncWriteExt;
        let (harness, _) =
            rpc_test_harness("the streamed response finishes after the dialog", 30.0).await;
        let ui = rpi_extensions::UiDialogMailbox::new();
        let (mut client, output, task) = start_test_rpc(harness, ui.clone());
        output.wait_for(|m| m["type"] == "ready").await;
        client
            .write_all(b"{\"type\":\"prompt\",\"id\":1,\"message\":\"test\"}\n")
            .await
            .unwrap();
        ui.handle(serde_json::json!({"requestId":"approval", "toolCallId":"call", "ui":{}}))
            .unwrap();
        output.wait_for(|m| m["type"] == "ui_dialog_request").await;
        client.write_all(b"{\"type\":\"ui_dialog_response\",\"requestId\":\"approval\",\"answer\":true}\n{\"type\":\"ping\",\"id\":2}\n").await.unwrap();
        output.wait_for(|m| m["id"] == 2).await;
        assert_eq!(ui.poll("approval").unwrap()["answer"], true);
        output
            .wait_for(|m| m["type"] == "ui_dialog_closed" && m["requestId"] == "approval")
            .await;
        client.shutdown().await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(output.messages().iter().any(|message| {
            message["type"] == "agent_settled" && message["outcome"] == "completed"
        }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rpc_notifies_client_when_an_approval_is_cancelled() {
        use tokio::io::AsyncWriteExt;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let ui = rpi_extensions::UiDialogMailbox::new();
        let (mut client, output, task) = start_test_rpc(harness, ui.clone());
        output.wait_for(|m| m["type"] == "ready").await;
        ui.handle(serde_json::json!({"requestId":"cancelled", "toolCallId":"c", "ui":{}}))
            .unwrap();
        output.wait_for(|m| m["type"] == "ui_dialog_request").await;
        ui.cancel_tool_call("c");
        output
            .wait_for(|m| m["type"] == "ui_dialog_closed" && m["requestId"] == "cancelled")
            .await;
        // The notification must not consume the cancellation meant for the plugin.
        assert_eq!(ui.poll("cancelled").unwrap()["status"], "cancelled");
        client.shutdown().await.unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn rpc_accepts_native_dialog_responses_without_consuming_plugin_answers() {
        use crate::remote::protocol::RemoteCommand;
        use tokio::io::AsyncWriteExt;
        let harness = AgentHarness::create(Default::default()).await.unwrap();
        let ui = rpi_extensions::UiDialogMailbox::new();
        let (mut client, output, task) = start_test_rpc(harness, ui.clone());
        output.wait_for(|m| m["type"] == "ready").await;
        for (request_id, answer, response_id) in [
            (
                "answered",
                Some(serde_json::json!({"values":["No"],"kind":"selector"})),
                5,
            ),
            ("cancelled", None, 6),
        ] {
            ui.handle(serde_json::json!({"requestId":request_id,"toolCallId":request_id,"ui":{}}))
                .unwrap();
            output
                .wait_for(|m| m["type"] == "ui_dialog_request" && m["requestId"] == request_id)
                .await;
            let command = RemoteCommand::UiDialogResponse {
                request_id: request_id.into(),
                cancelled: answer.is_none(),
                answer,
            }
            .with_id(response_id);
            client
                .write_all(format!("{command}\n").as_bytes())
                .await
                .unwrap();
            let ack = output.wait_for(|m| m["id"] == response_id).await;
            assert_eq!(ack["data"]["accepted"], true);
            let result = ui.poll(request_id).unwrap();
            if request_id == "answered" {
                assert_eq!(result["answer"]["values"][0], "No");
            } else {
                assert_eq!(result["status"], "cancelled");
            }
        }
        client.shutdown().await.unwrap();
        assert_eq!(task.await.unwrap(), 0);
    }

    fn assistant(text: &str, stop: StopReason) -> AssistantMessage {
        AssistantMessage {
            role: rpi_ai::types::AssistantRole,
            content: vec![Content::Text(TextContent {
                kind: TextContentType,
                text: text.into(),
                text_signature: None,
            })],
            api: rpi_ai::Api::AnthropicMessages,
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            response_model: None,
            response_id: None,
            usage: Usage::zero(),
            stop_reason: stop,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
        }
    }

    #[test]
    fn assistant_text_concatenates_text_blocks() {
        let m = assistant("hello", StopReason::Stop);
        assert_eq!(assistant_text(&m), "hello");
    }

    #[tokio::test]
    async fn print_only_outputs_the_last_prompt_result() {
        use rpi_ai::providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep};
        use rpi_ai::types::DeferredHandle;

        for stop in [StopReason::Stop, StopReason::Error, StopReason::Deferred] {
            let script = FauxScript::new().with_text("earlier answer");
            let provider = FauxProvider::new(script.clone());
            let mut final_message = faux_assistant_message("final answer", stop);
            if stop == StopReason::Error {
                final_message.error_message = Some("scripted error".into());
            }
            if stop == StopReason::Deferred {
                let model = provider.default_model();
                final_message.deferred = Some(DeferredHandle {
                    provider: model.provider.clone(),
                    model_id: model.id.clone(),
                    api: model.api.as_str().into(),
                    id: "print-deferred".into(),
                    expires_at: None,
                    poll_after_ms: None,
                    data: None,
                });
            }
            script.append_responses(vec![FauxStep::message(final_message)]);
            let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
                model: provider.default_model().clone(),
                models: vec![provider],
                ..Default::default()
            })
            .await
            .unwrap();
            let mut output = Vec::new();
            let status = print_to(
                &harness,
                Some("first prompt".into()),
                &["second prompt".into()],
                Vec::new(),
                &mut output,
            )
            .await;
            if stop == StopReason::Stop {
                assert_eq!(status, 0);
                assert_eq!(output, b"final answer\n");
            } else {
                assert_eq!(status, 1, "{stop:?}");
                assert!(output.is_empty(), "{stop:?}: {output:?}");
            }
        }
    }

    #[tokio::test]
    async fn print_output_strips_terminal_control_sequences() {
        use rpi_ai::providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep};

        let script = FauxScript::new();
        script.append_responses(vec![FauxStep::message(faux_assistant_message(
            "before \u{1b}[2J after \u{1b}]0;title\u{7}",
            StopReason::Stop,
        ))]);
        let provider = FauxProvider::new(script);
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            ..Default::default()
        })
        .await
        .unwrap();
        let mut output = Vec::new();
        let status = print_to(
            &harness,
            Some("prompt".into()),
            &[],
            Vec::new(),
            &mut output,
        )
        .await;
        assert_eq!(status, 0);
        assert_eq!(
            output, b"before  after \n",
            "raw terminal controls reached stdout: {output:?}"
        );
    }

    #[test]
    fn outcome_exit_code_maps_failed_aborted_to_1() {
        let failed = HarnessRunOutcome::Failed {
            leaf_id: "l".into(),
            error: OperationError {
                code: "boom".into(),
                message: "boom".into(),
            },
            final_entry_id: None,
            final_message: None,
        };
        assert_eq!(outcome_exit_code(&failed), 1);
        let completed = HarnessRunOutcome::Completed {
            leaf_id: "l".into(),
            final_entry_id: "e".into(),
            final_message: assistant("ok", StopReason::Stop),
        };
        assert_eq!(outcome_exit_code(&completed), 0);
    }

    #[test]
    fn run_end_outcome_str_roundtrip() {
        assert_eq!(run_end_outcome_str(RunEndOutcome::Completed), "completed");
        assert_eq!(run_end_outcome_str(RunEndOutcome::Aborted), "aborted");
        assert_eq!(run_end_outcome_str(RunEndOutcome::Failed), "failed");
    }

    #[test]
    fn agent_event_projection_keeps_terminal_and_tool_payloads() {
        let end = agent_event_json(&AgentEvent::AgentEnd { messages: vec![] });
        assert_eq!(end["type"], "agent_end");
        assert_eq!(end["messages"], serde_json::json!([]));

        let tool = agent_event_json(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "call-1".into(),
            tool_name: "read".into(),
            result: AgentToolResult::text("hello"),
            is_error: false,
        });
        assert_eq!(tool["type"], "tool_execution_end");
        assert_eq!(tool["result"]["content"][0]["text"], "hello");
        assert_eq!(tool["result"]["terminate"], false);

        let retry = agent_event_json(&AgentEvent::RetryScheduled {
            attempt: 3,
            max_retries: 10,
            delay_ms: 8_000,
            error: "503 service unavailable".into(),
        });
        assert_eq!(retry["type"], "retry_scheduled");
        assert_eq!(retry["attempt"], 3);
        assert_eq!(retry["maxRetries"], 10);
        assert_eq!(retry["delayMs"], 8_000);
        assert_eq!(retry["error"], "503 service unavailable");
    }
}

#[cfg(test)]
mod session_storage_notice_tests {
    use super::session_storage_notice;

    /// Print mode cannot recover a refused write by exporting: it is about to
    /// exit and offers no interactive `/export`. The message must say what was
    /// lost instead of naming a recovery the user cannot run from here.
    #[test]
    fn the_headless_notice_does_not_promise_an_unavailable_recourse() {
        let notice = session_storage_notice("disk full");
        assert!(notice.contains("disk full"), "{notice}");
        assert!(
            !notice.contains("/export"),
            "print mode has no interactive /export: {notice}"
        );
        assert!(
            notice.contains("cannot restore it later"),
            "the notice must say the turn is not coming back: {notice}"
        );
    }
}

#[cfg(test)]
#[path = "modes/native_durable_shutdown_tests.rs"]
mod native_durable_shutdown_tests;

#[cfg(test)]
mod native_durable_admission_tests {
    use super::*;
    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[tokio::test]
    async fn native_durable_overload_is_bounded_and_does_not_admit_mutations() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (out, writer, _) = start_rpc_writer(
            Capture(bytes.clone()),
            crate::args::RpcMessageUpdates::default(),
        );
        let capacity = Arc::new(tokio::sync::Semaphore::new(
            crate::native_durable::MAX_IN_FLIGHT,
        ));
        let mut permits: Vec<_> = (0..crate::native_durable::MAX_IN_FLIGHT)
            .map(|i| {
                admit_durable_rpc(&capacity, &out, serde_json::json!(i), "get_durable_state")
                    .unwrap()
            })
            .collect();
        assert!(admit_durable_rpc(
            &capacity,
            &out,
            serde_json::json!("overflow"),
            "durable_mutate"
        )
        .is_none());
        assert_eq!(capacity.available_permits(), 0);
        drop(permits.pop());
        let released = admit_durable_rpc(
            &capacity,
            &out,
            serde_json::json!("available"),
            "get_durable_state",
        )
        .unwrap();
        assert_eq!(capacity.available_permits(), 0);
        drop(released);
        drop(permits);
        drop(out);
        writer.await.unwrap().unwrap();
        let response: serde_json::Value = serde_json::from_slice(&bytes.lock().unwrap()).unwrap();
        assert_eq!(response["id"], "overflow");
        assert_eq!(response["success"], false);
        assert_eq!(response["errorDetails"]["code"], "busy");
        assert_eq!(
            capacity.available_permits(),
            crate::native_durable::MAX_IN_FLIGHT
        );
    }
}

#[cfg(test)]
mod model_round_trip_tests {
    use super::*;

    #[tokio::test]
    async fn exact_rpc_selection_survives_catalog_binding_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let home =
            crate::config::AgentHome::from_option(Some(directory.path().to_owned())).unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            r#"{
            "providers": {"gateway": {"api":"anthropic-messages","apiKey":"fixture",
                "models":[{"id":"foo","baseUrl":"https://lower.example.test"},
                          {"id":"FoO","baseUrl":"https://upper.example.test"}]}}
        }"#,
        )
        .unwrap();
        let resolved =
            crate::provider::resolve(&home, Some("gateway"), Some("foo"), None, None, None)
                .unwrap();
        let catalog = crate::provider::authenticated_catalog(&resolved);
        let available = rpc_get_available_models(&catalog);
        let models = available["models"].as_array().unwrap();
        for id in ["foo", "FoO"] {
            assert!(
                models
                    .iter()
                    .any(|model| model["provider"] == "gateway" && model["id"] == id),
                "{models:?}"
            );
        }
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: resolved.model,
            models: resolved.providers,
            ..Default::default()
        })
        .await
        .unwrap();
        let lane = harness.lane("main");
        let request = serde_json::json!({"provider":"gateway","modelId":"FoO"});
        let response = rpc_set_model_defaults(&lane, &catalog, &request, &home)
            .await
            .unwrap();
        assert_eq!(response["saved"], true, "{response}");
        let switched = lane.get_model().await.unwrap();
        assert_eq!(switched.id, "FoO");
        assert_eq!(switched.base_url, "https://upper.example.test");
        let restarted = crate::provider::resolve(&home, None, None, None, None, None).unwrap();
        assert_eq!(restarted.model.id, "FoO");
        assert_eq!(restarted.model.base_url, "https://upper.example.test");
        assert!(rpc_resolve_model(
            &catalog,
            &serde_json::json!({"provider":"gateway","modelId":"FOO"})
        )
        .is_err());
    }
}
