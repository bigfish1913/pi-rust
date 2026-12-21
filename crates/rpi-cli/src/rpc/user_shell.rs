//! User-entered shell commands for an explicitly enabled local RPC child.

use std::{path::PathBuf, sync::Arc};

use rpi_harness::{
    agent_harness::{AgentHarness, AgentLane},
    messages::bash_execution_message,
};
use rpi_tools::{
    shell_output::{execute_shell_with_capture, ShellCaptureOptions},
    ExecutionEnv,
};
use serde_json::{json, Value};
use tokio::{sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::writer::{write_line, RpcWriter};

pub(crate) fn enabled() -> bool {
    std::env::var_os("RPI_RPC_LOCAL_USER_SHELL").as_deref() == Some(std::ffi::OsStr::new("1"))
}

/// Run the check inside the cancellable worker so the RPC reader can
/// still service aborts and plugin UI requests while the callback runs.
pub(crate) async fn capture_user_shell(
    harness: &AgentHarness,
    env: &Arc<dyn ExecutionEnv>,
    command: &str,
    excluded: bool,
    source: &str,
    options: ShellCaptureOptions<'_>,
) -> Result<rpi_tools::shell_output::ShellCaptureResult, String> {
    let signal = options.cancel.cloned().unwrap_or_default();
    let event = json!({"command":command,"excludeFromContext":excluded,"source":source});
    let decision = harness
        .check_operation("before_user_bash", event, signal.clone())
        .await
        .map_err(|e| e.to_string())?;
    if signal.is_cancelled() {
        return Err("Shell command cancelled".into());
    }
    if let Some(value) = decision {
        let output = value.as_str().ok_or("invalid handled output")?;
        let truncation = rpi_tools::truncate::truncate_tail(output, Default::default());
        return Ok(rpi_tools::shell_output::ShellCaptureResult {
            output: truncation.content.clone(),
            truncated: truncation.truncated,
            truncation,
            last_line_bytes: output.lines().next_back().map_or(0, str::len),
            full_output_path: None,
            cancelled: false,
            exit_code: Some(0),
            execution_error: None,
        });
    }
    execute_shell_with_capture(env, command, options)
        .await
        .map_err(|e| e.to_string())
}

pub(crate) struct UserShell {
    id: String,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl UserShell {
    pub(crate) fn start(
        request: &Value,
        harness: AgentHarness,
        lane: Arc<dyn AgentLane>,
        env: Arc<dyn ExecutionEnv>,
        cwd: PathBuf,
        out: RpcWriter,
    ) -> Result<Self, String> {
        let command = request["command"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty() && text.len() <= 65_536 && !text.contains('\0'))
            .ok_or("Shell command must contain 1–65536 bytes of text")?
            .to_owned();
        let excluded = request["excludeFromContext"] == true;
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let id = uuid::Uuid::new_v4().to_string();
        let worker_id = id.clone();
        let task = tokio::spawn(async move {
            let (progress, mut updates) = watch::channel(String::new());
            let options = ShellCaptureOptions {
                cwd: Some(cwd),
                cancel: Some(&worker_cancel),
                on_chunk: Some(Box::new(move |_, read| {
                    let output = read().output;
                    let mut from = output.len().saturating_sub(8192);
                    while !output.is_char_boundary(from) {
                        from += 1;
                    }
                    progress.send_replace(output[from..].to_owned());
                })),
                return_execution_errors: true,
                ..Default::default()
            };
            let capture = capture_user_shell(&harness, &env, &command, excluded, "rpc", options);
            tokio::pin!(capture);
            let result = loop {
                tokio::select! {
                    result = &mut capture => break result,
                    Ok(()) = updates.changed() => {
                        let text = updates.borrow_and_update().clone();
                        out.try_write_line(&json!({"type":"user_shell_progress","shellId":worker_id,"output":text}));
                    }
                }
            };
            let (output, exit_code, cancelled, truncated, path) = match result {
                Ok(capture) => {
                    let mut output = capture.output;
                    if let Some(error) = capture.execution_error {
                        if !output.is_empty() {
                            output.push('\n');
                        }
                        output.push_str(&format!("Shell command failed: {error}"));
                    }
                    (
                        output,
                        capture.exit_code,
                        capture.cancelled,
                        capture.truncated,
                        capture
                            .full_output_path
                            .map(|path| path.to_string_lossy().into_owned()),
                    )
                }
                Err(error) => (
                    format!("Shell command failed: {error}"),
                    None,
                    worker_cancel.is_cancelled(),
                    false,
                    None,
                ),
            };
            let message = bash_execution_message(
                &command,
                output,
                exit_code,
                cancelled,
                truncated,
                path,
                Some(excluded),
                crate::modes::rpc_now_ms(),
            );
            let result = lane.append_message(message.clone()).await;
            write_line(&out, &json!({"type":"user_shell_finished","shellId":worker_id,
                "entryId":result.as_ref().ok(),"error":result.err().map(|error| error.to_string()),"message":message})).await;
        });
        Ok(Self {
            id,
            cancel,
            task: Some(task),
        })
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn is_active(&self) -> bool {
        self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(crate) async fn shutdown(mut self) {
        self.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for UserShell {
    fn drop(&mut self) {
        self.cancel();
    }
}
