//! Single-owner bounded stdout writer for the native RPC transport.
#[cfg(test)]
use std::io::Write;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct RpcWriter {
    sender: tokio::sync::mpsc::Sender<Vec<u8>>,
    failed: CancellationToken,
    mode: crate::args::RpcMessageUpdates,
}

#[cfg(test)]
pub(crate) fn start_rpc_writer<W: Write + Send + 'static>(
    mut output: W,
    mode: crate::args::RpcMessageUpdates,
) -> (
    RpcWriter,
    tokio::task::JoinHandle<std::io::Result<()>>,
    CancellationToken,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let failed = CancellationToken::new();
    let failure_signal = failed.clone();
    let runtime = tokio::runtime::Handle::current();
    let task = tokio::task::spawn_blocking(move || {
        let result = (|| {
            loop {
                let first = runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = failure_signal.cancelled() => None,
                        line = rx.recv() => line,
                    }
                });
                let Some(first) = first else { break };
                // Coalesce queued frames into one write+flush burst. Streamed
                // deltas and batched responses otherwise pay a syscall pair per
                // frame on the blocking writer thread.
                output.write_all(&first)?;
                let mut batch_bytes = first.len();
                for _ in 1..64 {
                    if batch_bytes >= 256 * 1024 || failure_signal.is_cancelled() {
                        break;
                    }
                    match rx.try_recv() {
                        Ok(next) => {
                            batch_bytes += next.len();
                            output.write_all(&next)?;
                        }
                        Err(_) => break,
                    }
                }
                output.flush()?;
            }
            if failure_signal.is_cancelled() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "RPC transport failed",
                ))
            } else {
                output.flush()
            }
        })();
        if result.is_err() {
            failure_signal.cancel();
        }
        result
    });
    (
        RpcWriter {
            sender: tx,
            failed: failed.clone(),
            mode,
        },
        task,
        failed,
    )
}


/// Non-blocking async transport writer: runs as a Tokio task on the runtime
/// instead of pinning a `spawn_blocking` OS thread for the session lifetime.
/// This lets a shared Host hold hundreds of socket sessions on only a handful
/// of worker threads.
pub(crate) fn start_async_rpc_writer<W>(
    mut output: W,
    mode: crate::args::RpcMessageUpdates,
) -> (
    RpcWriter,
    tokio::task::JoinHandle<std::io::Result<()>>,
    CancellationToken,
)
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncWriteExt;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(128);
    let failed = CancellationToken::new();
    let failure_signal = failed.clone();
    let task = tokio::spawn(async move {
        let result: std::io::Result<()> = async {
            loop {
                let first = tokio::select! {
                    biased;
                    _ = failure_signal.cancelled() => None,
                    line = rx.recv() => line,
                };
                let Some(first) = first else { break };
                output.write_all(&first).await?;
                // Coalesce queued frames into a single flush burst.
                let mut batch_bytes = first.len();
                for _ in 1..64 {
                    if batch_bytes >= 256 * 1024 || failure_signal.is_cancelled() {
                        break;
                    }
                    match rx.try_recv() {
                        Ok(next) => {
                            batch_bytes += next.len();
                            output.write_all(&next).await?;
                        }
                        Err(_) => break,
                    }
                }
                output.flush().await?;
            }
            output.flush().await
        }
        .await;
        if result.is_err() {
            failure_signal.cancel();
        }
        result
    });
    (
        RpcWriter {
            sender: tx,
            failed: failed.clone(),
            mode,
        },
        task,
        failed,
    )
}

fn encode_line(value: &serde_json::Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
    line.push(b'\n');
    line
}

impl RpcWriter {
    pub(crate) fn failure(&self) -> CancellationToken {
        self.failed.clone()
    }

    async fn enqueue(&self, line: Vec<u8>) -> std::io::Result<()> {
        tokio::select! {
            biased;
            _ = self.failed.cancelled() => Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "RPC writer failed")),
            result = self.sender.send(line) => result.map_err(|_| {
                self.failed.cancel();
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "RPC writer closed")
            }),
        }
    }

    /// Only external requests have an enqueue deadline. Ordinary healthy
    /// producers retain backpressure, but all wake on authoritative failure.
    pub(crate) async fn write_bounded(&self, value: &serde_json::Value) -> std::io::Result<()> {
        match tokio::time::timeout(
            std::time::Duration::from_millis(200),
            self.enqueue(encode_line(value)),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                self.failed.cancel();
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "RPC external request queue stalled",
                ))
            }
        }
    }

    /// Reserve external-request capacity without publishing any bytes. Dropping
    /// this future (or its permit) has no output side effects. The caller can
    /// commit the permit synchronously under its own lifecycle gate.
    pub(crate) async fn reserve_bounded(
        &self,
    ) -> std::io::Result<tokio::sync::mpsc::OwnedPermit<Vec<u8>>> {
        let reserve = async {
            tokio::select! {
                biased;
                _ = self.failed.cancelled() => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe, "RPC writer failed",
                )),
                result = self.sender.clone().reserve_owned() => result.map_err(|_| {
                    self.failed.cancel();
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "RPC writer closed")
                }),
            }
        };
        match tokio::time::timeout(std::time::Duration::from_millis(200), reserve).await {
            Ok(result) => result,
            Err(_) => {
                self.failed.cancel();
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "RPC external request queue stalled",
                ))
            }
        }
    }

    /// RAII closure notification cannot await. Failure to queue is an
    /// authoritative transport failure, not a silently lost notification.
    pub(crate) fn try_write_line(&self, value: &serde_json::Value) {
        if !self.failed.is_cancelled() && self.sender.try_send(encode_line(value)).is_err() {
            self.failed.cancel();
        }
    }
}

pub(crate) async fn write_line(out: &RpcWriter, value: &serde_json::Value) {
    let _ = out.enqueue(encode_line(value)).await;
}

pub(crate) async fn write_agent_event(out: &RpcWriter, event: &rpi_agent::events::AgentEvent) {
    let mut line = super::events::encode(event, out.mode).unwrap_or_else(|_| b"null".to_vec());
    line.push(b'\n');
    let _ = out.enqueue(line).await;
}

pub(crate) async fn write_observed_agent_event(
    out: &RpcWriter,
    event: &rpi_agent::events::AgentEvent,
    identity: &rpi_harness::execution::ExecutionIdentity,
    run_id: &str,
) {
    let Ok(mut line) = super::events::encode(event, out.mode) else {
        out.failed.cancel();
        return;
    };
    // Preserve the snapshot encoder's allocation behavior: append identity
    // without materializing and reserializing the entire message as a Value.
    let metadata = serde_json::to_vec(&serde_json::json!({
        "executionId":identity.execution_id, "requestId":identity.request_id,
        "lane":identity.lane, "runId":run_id,
    }))
    .unwrap();
    if line.pop() != Some(b'}') {
        out.failed.cancel();
        return;
    }
    line.push(b',');
    line.extend_from_slice(&metadata[1..]);
    line.push(b'\n');
    let _ = out.enqueue(line).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("external_tools_writer_tests.rs");
}
