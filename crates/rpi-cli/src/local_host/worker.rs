//! Native extensions and their resources are confined to the session process.

use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::sys::resource::{getrlimit, setrlimit, Resource};
use nix::unistd::{dup2, getppid};
use serde::{Deserialize, Serialize};
use tokio::io::{self as async_io, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::rpc::framing::read_frame;

use super::{
    read_json, serve_session, write_json, AgentHome, AreaConfig, OpenReply, OpenSession,
    DAEMON_COMMAND, MAX_CAPACITY_REJECTIONS, WRITE_TIMEOUT,
};

pub(super) const COMMAND: &str = "--session-worker";
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_WORKER_FDS: nix::sys::resource::rlim_t = 1024;

#[derive(Deserialize, Serialize)]
pub(super) struct Startup {
    pub host_pid: u32,
    pub session_dir: Option<PathBuf>,
    pub profile: AreaConfig,
}

pub(super) fn broker_capacity(configured: usize) -> Result<usize, String> {
    let (soft, _) = getrlimit(Resource::RLIMIT_NOFILE).map_err(|e| e.to_string())?;
    let soft = usize::try_from(soft).unwrap_or(usize::MAX);
    // Keep headroom for the listener, runtime, errors and a worker being
    // spawned. Each connection can use a client socket, worker socket and pidfd.
    let available = soft.saturating_sub(32 + MAX_CAPACITY_REJECTIONS) / 3;
    if available == 0 {
        return Err("local Host descriptor limit is too low for session workers".into());
    }
    Ok(configured.min(available))
}

/// Keep a worker executable for the broker's lifetime. The area lock ensures
/// that only one broker uses this path, including when replacing a copy left
/// by a broker that exited without cleanup.
pub(super) fn pin_executable(directory: &Path) -> io::Result<tempfile::TempPath> {
    let staging = tempfile::tempdir_in(directory)?;
    let snapshot = staging.path().join("rpi");
    // An absent destination lets macOS clone the file on the same volume.
    fs::copy(std::env::current_exe()?, &snapshot)?;
    fs::set_permissions(&snapshot, Permissions::from_mode(0o500))?;
    let executable = directory.join("worker-rpi");
    fs::rename(snapshot, &executable)?;
    tempfile::TempPath::try_from_path(executable)
}

pub(super) async fn serve(
    stream: UnixStream,
    startup: &Startup,
    executable: &Path,
    shutdown: CancellationToken,
) -> Result<(), String> {
    let (input, mut output) = stream.into_split();
    let mut input = BufReader::new(input);
    let open = tokio::select! {
        _ = shutdown.cancelled() => return Ok(()),
        open = timeout(WRITE_TIMEOUT, read_frame(&mut input)) => {
            open.map_err(|_| "local Host opening request timed out")?
                .map_err(|error| error.to_string())?
        }
    };
    // The socket readiness probe disconnects without opening a session.
    let Some(open) = open else { return Ok(()) };
    let expects_open_reply = serde_json::from_slice::<OpenSession>(&open)
        .map_err(|error| error.to_string())?
        .mini
        .is_none();
    let (mut stream, mut child) = match spawn(executable) {
        Ok(worker) => worker,
        Err(error) => {
            return write_json(
                &mut output,
                &OpenReply::Error {
                    message: format!("could not start local Host session worker: {error}"),
                },
            )
            .await;
        }
    };
    let relayed = async {
        write_json(&mut stream, startup).await?;
        timeout(WRITE_TIMEOUT, stream.write_all(&open))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        relay(
            stream,
            &mut input,
            &mut output,
            shutdown,
            expects_open_reply,
        )
        .await
        .map_err(|e| e.to_string())
    }
    .await;

    // Keep the client's write half open until the process is reaped. Seeing
    // EOF means the transcript lease and all process-owned resources are gone.
    match timeout(WRITE_TIMEOUT, child.wait()).await {
        Ok(status) => status.map_err(|e| e.to_string())?,
        Err(_) => {
            child.start_kill().map_err(|e| e.to_string())?;
            child.wait().await.map_err(|e| e.to_string())?
        }
    };
    relayed
}

fn spawn(executable: &Path) -> io::Result<(UnixStream, Child)> {
    let (broker, worker) = UnixStream::pair()?;
    let fd = OwnedFd::from(worker.into_std()?);
    let mut command = Command::new(executable);
    command
        .args([DAEMON_COMMAND, COMMAND])
        .stdin(Stdio::from(fd))
        .kill_on_drop(true);
    // The worker serves one session. Avoid a full CPU-sized Tokio pool for
    // every open tab unless the operator provided a pool size explicitly.
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        command.env("TOKIO_WORKER_THREADS", "2");
    }
    Ok((broker, command.spawn()?))
}

async fn relay(
    stream: UnixStream,
    input: &mut BufReader<OwnedReadHalf>,
    output: &mut OwnedWriteHalf,
    shutdown: CancellationToken,
    expects_open_reply: bool,
) -> io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let to_worker = async {
        tokio::select! {
            _ = shutdown.cancelled() => {},
            result = async_io::copy(input, &mut writer) => { result?; }
        }
        writer.shutdown().await
    };
    let to_client = async {
        let mut buffer = [0; 8192];
        let mut count = if expects_open_reply {
            timeout(STARTUP_TIMEOUT, reader.read(&mut buffer)).await??
        } else {
            reader.read(&mut buffer).await?
        };
        while count != 0 {
            timeout(WRITE_TIMEOUT, output.write_all(&buffer[..count])).await??;
            count = reader.read(&mut buffer).await?;
        }
        Ok(())
    };
    tokio::pin!(to_worker, to_client);
    tokio::select! {
        result = &mut to_worker => {
            result?;
            timeout(SETTLE_TIMEOUT, &mut to_client).await?
        }
        result = &mut to_client => result,
    }
}

pub(super) async fn run() -> Result<(), String> {
    // Use a private inherited socket for both directions so extensions cannot
    // corrupt the session protocol by writing to their normal stdout.
    let fd = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| e.to_string())?;
    let null = File::open("/dev/null").map_err(|e| e.to_string())?;
    dup2(null.as_raw_fd(), nix::libc::STDIN_FILENO).map_err(|e| e.to_string())?;
    drop(null);
    let stream = UnixStream::from_std(std::os::unix::net::UnixStream::from(fd))
        .map_err(|e| e.to_string())?;
    let (input, output) = stream.into_split();
    let mut input = BufReader::new(input);
    let Some(startup) = read_json::<Startup>(&mut input).await? else {
        return Ok(());
    };
    if getppid().as_raw() as u32 != startup.host_pid {
        return Err("local Host worker lost its broker".into());
    }
    // Leave a single misbehaving worker a bounded share of system descriptors.
    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).map_err(|e| e.to_string())?;
    setrlimit(
        Resource::RLIMIT_NOFILE,
        soft.min(MAX_WORKER_FDS),
        hard.min(MAX_WORKER_FDS),
    )
    .map_err(|e| e.to_string())?;
    let host_pid = startup.host_pid;
    // On a hard broker exit the socket closes, but an extension can be stuck
    // in its startup or shutdown callback. Reap the process in that case too.
    std::thread::Builder::new()
        .name("local-host-parent".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            if getppid().as_raw() as u32 != host_pid {
                // SAFETY: The broker is gone. Exit only this worker, without
                // calling native extension destructors that could hang.
                unsafe { nix::libc::_exit(super::EXIT_RUNTIME) };
            }
        })
        .map_err(|e| e.to_string())?;
    let Some(open) = read_json(&mut input).await? else {
        return Ok(());
    };
    serve_session(input, output, open, AgentHome::process(), startup).await
}
