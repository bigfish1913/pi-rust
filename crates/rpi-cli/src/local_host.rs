//! Each area runs independent TUI, RPC, and Mini sessions in one local Host.
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rpi_harness::agent_harness::AgentLane;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::CancellationToken;

use crate::app::{EXIT_RUNTIME, EXIT_USAGE};
use crate::args::{Args, Mode};
use crate::config::AgentHome;
mod rpc;
mod terminal;
mod terminal_event;
pub(crate) use terminal::{HostTerminal, NativeInput};

pub(crate) const DAEMON_COMMAND: &str = "__rpi_local_host";
const DEFAULT_AREA: &str = "default";
const VERSION: u32 = 1;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const DEFAULT_MAX_AGENTS: usize = 256;
const DEFAULT_IDLE_TIMEOUT_SECONDS: u32 = 900;
const MAX_CONFIGURED_AGENTS: usize = 256;
const MAX_CAPACITY_REJECTIONS: usize = 8;
const SHORT_SOCKET_ROOT: &str = "/tmp";

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct HostConfig {
    default_area: Option<String>,
    areas: BTreeMap<String, AreaConfig>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct AreaConfig {
    provider: Option<String>,
    model: Option<String>,
    tools: Option<Vec<String>>,
    max_agents: Option<usize>,
    #[serde(default = "default_idle_timeout_seconds")]
    idle_timeout_seconds: u32,
}

fn default_idle_timeout_seconds() -> u32 {
    DEFAULT_IDLE_TIMEOUT_SECONDS
}

impl Default for AreaConfig {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            tools: None,
            max_agents: None,
            idle_timeout_seconds: DEFAULT_IDLE_TIMEOUT_SECONDS,
        }
    }
}

impl HostConfig {
    fn load(home: &AgentHome) -> Result<Self, String> {
        let path = home
            .root()
            .map_err(|error| error.to_string())?
            .join("host.json");
        let invalid =
            |message: &str| format!("invalid Host configuration {}: {message}", path.display());
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(invalid(&error.to_string())),
        };
        if !file
            .metadata()
            .map_err(|error| invalid(&error.to_string()))?
            .is_file()
        {
            return Err(invalid("expected a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| invalid(&error.to_string()))?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err(invalid("file exceeds 64 KiB"));
        }
        let config: Self =
            serde_json::from_slice(&bytes).map_err(|error| invalid(&error.to_string()))?;
        for area in config.default_area.iter().chain(config.areas.keys()) {
            if !valid_area(area) {
                return Err(invalid(&format!("invalid area name {area:?}")));
            }
        }
        for (area, profile) in &config.areas {
            if profile
                .max_agents
                .is_some_and(|count| !(1..=MAX_CONFIGURED_AGENTS).contains(&count))
            {
                return Err(invalid(&format!(
                    "area {area:?} maxAgents must be between 1 and {MAX_CONFIGURED_AGENTS}"
                )));
            }
            let mut values = profile
                .provider
                .iter()
                .chain(profile.model.iter())
                .chain(profile.tools.iter().flatten());
            if values.any(|value| value.trim().is_empty()) {
                return Err(invalid(&format!(
                    "area {area:?} contains an empty provider, model, or tool name"
                )));
            }
        }
        Ok(config)
    }
}

#[derive(Serialize, Deserialize)]
struct OpenSession {
    version: u32,
    workspace: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mini: Option<Box<MiniRequest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal: Option<terminal::TerminalRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rpc: Option<Box<rpc::Request>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MiniRequest {
    input: crate::mini::Input,
    provider: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    thinking: Option<rpi_ai::ThinkingLevel>,
    timeout: Option<Duration>,
    stream_idle_timeout: Option<Duration>,
    trust_override: Option<bool>,
    tools: Option<Vec<String>>,
    exclude_tools: Option<Vec<String>>,
    no_tools: bool,
    no_builtin_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_skills: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_prompt_templates: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_context_files: bool,
    system_prompt: Option<String>,
    append_system_prompt: Vec<String>,
    debug_system_prompt: bool,
}

impl MiniRequest {
    fn new(args: Args, input: crate::mini::Input) -> Self {
        Self {
            input,
            provider: args.provider,
            model: args.model,
            api_key: args.api_key,
            base_url: args.base_url,
            thinking: args.thinking,
            timeout: args.timeout,
            stream_idle_timeout: args.stream_idle_timeout,
            trust_override: args.trust_override,
            tools: args.tools,
            exclude_tools: args.exclude_tools,
            no_tools: args.no_tools,
            no_builtin_tools: args.no_builtin_tools,
            no_skills: args.no_skills,
            no_prompt_templates: args.no_prompt_templates,
            no_context_files: args.no_context_files,
            system_prompt: args.system_prompt,
            append_system_prompt: args.append_system_prompt,
            debug_system_prompt: args.debug_system_prompt,
        }
    }

    fn into_run(self, area: Args) -> (Args, crate::mini::Input) {
        let args = Args {
            mini: true,
            no_session: true,
            no_extensions: true,
            provider: self.provider.or(area.provider),
            model: self.model.or(area.model),
            api_key: self.api_key,
            base_url: self.base_url,
            thinking: self.thinking,
            timeout: self.timeout,
            stream_idle_timeout: self.stream_idle_timeout,
            trust_override: self.trust_override,
            tools: self.tools,
            exclude_tools: self.exclude_tools,
            no_tools: self.no_tools,
            no_builtin_tools: self.no_builtin_tools,
            no_skills: self.no_skills,
            no_prompt_templates: self.no_prompt_templates,
            no_context_files: self.no_context_files,
            system_prompt: self.system_prompt,
            append_system_prompt: self.append_system_prompt,
            debug_system_prompt: self.debug_system_prompt,
            ..Args::default()
        };
        (args, self.input)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenReply {
    Opened {
        host_pid: u32,
        agent_id: String,
        session_id: String,
    },
    TerminalOpened,
    MiniFinished {
        exit_code: i32,
        text: Option<String>,
        diagnostics: Vec<String>,
    },
    Error {
        message: String,
    },
}

pub(crate) async fn run(mut args: Args) -> i32 {
    let requested = args.host.take().filter(|area| !area.is_empty());
    if !check_area(requested.as_deref()) {
        return EXIT_USAGE;
    }
    let home = AgentHome::process();
    let config = match HostConfig::load(&home) {
        Ok(config) => config,
        Err(message) => return exit_code(Err(message)),
    };
    let area = resolve_area(requested.as_deref(), &config);
    if args.mini {
        exit_code(run_mini_client(&home, area, args).await)
    } else if args.mode == Mode::Rpc {
        exit_code(rpc::run_client(&home, area, args).await)
    } else {
        exit_code(run_client(&home, area, &args).await)
    }
}

/// Transparent stdio↔shared-Host proxy used when `RPI_RPC_SHARED_HOST=1`.
#[cfg(unix)]
pub(crate) async fn run_rpc_proxy(args: Args) -> i32 {
    use sha2::{Digest, Sha256};
    let home = AgentHome::process();
    let area = if let Ok(area) = std::env::var("RPI_RPC_SHARED_AREA") {
        area
    } else {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let digest = Sha256::digest(cwd.as_os_str().as_bytes());
        let mut name = String::from("w-");
        for byte in &digest[..15] {
            name.push_str(&format!("{byte:02x}"));
        }
        name
    };
    match rpc::run_client(&home, &area, args).await {
        Ok(code) => code,
        Err(error) => exit_code(Err(error)),
    }
}

pub(crate) async fn run_daemon_command(args: &[String]) -> i32 {
    if args.len() > 1 {
        return EXIT_USAGE;
    }
    let requested = args.first().map(String::as_str);
    if !check_area(requested) {
        return EXIT_USAGE;
    }
    let home = AgentHome::process();
    let config = match HostConfig::load(&home) {
        Ok(config) => config,
        Err(message) => return exit_code(Err(message)),
    };
    let area = resolve_area(requested, &config);
    exit_code(
        run_daemon(&home, area, config.areas.get(area))
            .await
            .map(|()| 0),
    )
}

fn exit_code(result: Result<i32, String>) -> i32 {
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            EXIT_RUNTIME
        }
    }
}

fn check_area(area: Option<&str>) -> bool {
    if area.is_some_and(|area| !valid_area(area)) {
        eprintln!("error: Host area must start with a lowercase ASCII letter or digit and contain 1–32 lowercase ASCII letters, digits, hyphens or underscores");
        return false;
    }
    true
}

fn resolve_area<'a>(requested: Option<&'a str>, config: &'a HostConfig) -> &'a str {
    requested
        .or(config.default_area.as_deref())
        .unwrap_or(DEFAULT_AREA)
}

fn valid_area(area: &str) -> bool {
    let is_alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    area.len() <= 32
        && area.bytes().next().is_some_and(is_alphanumeric)
        && area
            .bytes()
            .all(|byte| is_alphanumeric(byte) || matches!(byte, b'-' | b'_'))
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no parameters and does not modify process state.
    unsafe { nix::libc::geteuid() }
}

fn host_directory(home: &AgentHome, area: &str) -> Result<PathBuf, String> {
    let root = home.root().map_err(|error| error.to_string())?;
    let base = root.join("local-host-v1");
    ensure_private_directory(&base)?;
    let directory = if area == DEFAULT_AREA {
        base
    } else {
        let directory = base.join(format!("area-{area}"));
        ensure_private_directory(&directory)?;
        directory
    };
    // Resolve aliases once, including macOS's /var and /tmp aliases.
    directory.canonicalize().map_err(|error| error.to_string())
}

fn ensure_private_directory(directory: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|error| format!("could not create local Host directory: {error}"))?;
    let metadata = fs::symlink_metadata(directory).map_err(|error| error.to_string())?;
    if !metadata.is_dir() || metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "local Host directory {} must be owned by the current user with no group or world access",
            directory.display()
        ));
    }
    Ok(())
}

/// The socket lives beside the area state when the OS accepts that path.
/// A long agent directory or area name exceeds `sun_path`, so those areas use
/// a private per-user directory under `/tmp`. The file name is a digest of the
/// canonical area directory, so clients and the daemon derive the same path.
fn socket_path(directory: &Path) -> Result<PathBuf, String> {
    let local = directory.join("rpc.sock");
    // Use the platform's pathname limit so existing brokers remain reachable.
    if SocketAddr::from_pathname(&local).is_ok() {
        return Ok(local);
    }
    let root = Path::new(SHORT_SOCKET_ROOT).join(format!("rpi-host-{}", current_uid()));
    ensure_private_directory(&root)?;
    let digest = Sha256::digest(directory.as_os_str().as_bytes());
    let token: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let short = root.join(format!("{token}.sock"));
    if SocketAddr::from_pathname(&short).is_err() {
        return Err(format!(
            "local Host socket path is too long: {}",
            short.display()
        ));
    }
    Ok(short)
}

fn check_peer(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() != current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local Host peer belongs to another user",
        ));
    }
    Ok(())
}

async fn connect(area: &str, directory: &Path) -> Result<UnixStream, String> {
    let socket = socket_path(directory)?;
    let mut child: Option<Child> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(&socket).await {
            Ok(stream) => {
                check_peer(&stream).map_err(|error| error.to_string())?;
                if let Some(mut daemon) = child.take() {
                    // The daemon outlives the TUI. Reap a losing contender even
                    // when it exits after this client has connected.
                    tokio::spawn(async move {
                        let _ = rpi_tools::os_env::wait_for_child(&mut daemon).await;
                    });
                }
                return Ok(stream);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "local Host did not listen at {}: {error}",
                        socket.display()
                    ));
                }
                if let Some(daemon) = child.as_mut() {
                    // Reap a startup contender if another process acquired the lock.
                    if let Some(status) = daemon.try_wait().map_err(|error| error.to_string())? {
                        if !status.success() {
                            return Err(format!("local Host exited at startup: {status}"));
                        }
                    }
                } else {
                    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
                    child = Some(
                        Command::new(executable)
                            .args([DAEMON_COMMAND, area])
                            .env("MIMALLOC_PURGE_DELAY", "0")
                            .env("MIMALLOC_PAGE_FULL_RETAIN", "1")
                            .process_group(0)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                            .map_err(|error| format!("could not start local Host: {error}"))?,
                    );
                }
                sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(format!("could not connect to local Host: {error}")),
        }
    }
}

async fn run_daemon(
    home: &AgentHome,
    area: &str,
    profile: Option<&AreaConfig>,
) -> Result<(), String> {
    let directory = host_directory(home, area)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(directory.join("owner.lock"))
        .map_err(|error| format!("could not open local Host lock: {error}"))?;
    match fs2::FileExt::try_lock_exclusive(&lock) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(format!("could not acquire local Host lock: {error}")),
    }
    let socket = socket_path(&directory)?;
    match fs::symlink_metadata(&socket) {
        Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == current_uid() => {
            fs::remove_file(&socket).map_err(|error| error.to_string())?;
        }
        Ok(_) => return Err("local Host socket path is occupied".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let settings = home.settings().unwrap_or_default();
    crate::session::apply_process_proxy(settings.http_proxy.as_deref());
    let max_agents = profile
        .and_then(|config| config.max_agents)
        .unwrap_or(DEFAULT_MAX_AGENTS);
    let args = Args {
        mode: Mode::Rpc,
        session_dir: (area != DEFAULT_AREA).then(|| directory.join("sessions")),
        provider: profile.and_then(|config| config.provider.clone()),
        model: profile.and_then(|config| config.model.clone()),
        tools: profile.and_then(|config| config.tools.clone()),
        ..crate::args::parse_args(&[])
    };
    // Environment override for hosts launched on behalf of another service
    // (e.g. rpi-web's transport pool) that already runs its own session idle
    // reaper. Explicit `host.json` area configuration still wins when set.
    let env_idle = std::env::var("RPI_HOST_IDLE_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    let idle_timeout = profile
        .filter(|config| config.idle_timeout_seconds != 0)
        .map(|config| Duration::from_secs(u64::from(config.idle_timeout_seconds)))
        .or_else(|| {
            env_idle
                .filter(|seconds| *seconds != 0)
                .map(|seconds| Duration::from_secs(u64::from(seconds)))
        });
    // Share only opted-in images. Registrations and cleanup stay session-local.
    let plugin_images = Arc::new(
        host_directory(home, DEFAULT_AREA)
            .map(|root| {
                rpi_extensions::SharedPluginImages::with_cache_directory(
                    root.join("plugin-images-v1"),
                )
            })
            .unwrap_or_default(),
    );
    let mut termination = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| error.to_string())?;
    let listener = UnixListener::bind(&socket)
        .map_err(|error| format!("could not bind local Host socket: {error}"))?;
    let capacity = Arc::new(Semaphore::new(max_agents));
    let rejections = Arc::new(Semaphore::new(MAX_CAPACITY_REJECTIONS));
    let shutdown = CancellationToken::new();
    let mut connections = JoinSet::new();
    // Reap an idle daemon once no sessions have been connected for a long quiet
    // period (default 10 minutes; opt-out with RPI_HOST_DAEMON_IDLE_EXIT_SECONDS=0
    // or explicit host.json idleTimeoutSeconds config). Clients transparently
    // start a fresh daemon on their next connection.
    let idle_exit_after = if profile.is_some() {
        None
    } else {
        let secs = std::env::var("RPI_HOST_DAEMON_IDLE_EXIT_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(600);
        (secs > 0).then(|| Duration::from_secs(secs))
    };
    let mut last_activity = Instant::now();
    let accept_result = loop {
        let accepted = tokio::select! {
            biased;
            _ = termination.recv() => break Ok(()),
            _ = connections.join_next(), if !connections.is_empty() => {
                last_activity = Instant::now();
                continue;
            },
            _ = sleep(Duration::from_secs(30)), if idle_exit_after.is_some() => {
                if let Some(limit) = idle_exit_after {
                    if connections.is_empty() && last_activity.elapsed() >= limit {
                        break Ok(());
                    }
                }
                continue;
            },
            accepted = listener.accept() => accepted,
        };
        last_activity = Instant::now();
        let (stream, _) = match accepted {
            Ok(accepted) => accepted,
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(nix::libc::EMFILE | nix::libc::ENFILE)
                ) =>
            {
                // Existing sessions can finish and free descriptors while accepts back off.
                sleep(Duration::from_millis(100)).await;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => continue,
            Err(error) => break Err(error.to_string()),
        };
        if check_peer(&stream).is_err() {
            continue;
        }
        if let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() {
            let home = home.clone();
            let args = args.clone();
            let images = Arc::clone(&plugin_images);
            let lifetime = SessionLifetime {
                idle_timeout,
                shutdown: shutdown.child_token(),
            };
            connections.spawn(async move {
                let _permit = permit;
                if let Err(error) = serve_session(stream, home, args, images, lifetime).await {
                    tracing::debug!(%error, "local Host connection ended");
                }
            });
        } else if let Ok(permit) = Arc::clone(&rejections).try_acquire_owned() {
            let message = format!("Host area {area:?} is full (maxAgents: {max_agents})");
            let shutdown = shutdown.clone();
            connections.spawn(async move {
                let _permit = permit;
                let (input, mut output) = stream.into_split();
                let mut input = BufReader::new(input);
                // This peer owns no session. Shutdown need not wait for it to
                // finish a partial handshake or drain an error response.
                let reject = async {
                    if matches!(
                        timeout(WRITE_TIMEOUT, read_json::<OpenSession>(&mut input)).await,
                        Ok(Ok(Some(_)))
                    ) {
                        let _ = write_json(&mut output, &OpenReply::Error { message }).await;
                    }
                };
                tokio::select! {
                    _ = shutdown.cancelled() => {}
                    () = reject => {}
                }
            });
        }
    };
    drop(listener);
    shutdown.cancel();
    while connections.join_next().await.is_some() {}
    let _ = fs::remove_file(&socket);
    accept_result
}

pub(crate) struct SessionLifetime {
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) shutdown: CancellationToken,
}

async fn serve_session(
    stream: UnixStream,
    home: AgentHome,
    mut args: Args,
    plugin_images: Arc<rpi_extensions::SharedPluginImages>,
    lifetime: SessionLifetime,
) -> Result<(), String> {
    let (input, mut output) = stream.into_split();
    let mut input = BufReader::new(input);
    // A startup probe may disconnect without opening a session.
    let open = tokio::select! {
        _ = lifetime.shutdown.cancelled() => return Ok(()),
        result = timeout(WRITE_TIMEOUT, read_json::<OpenSession>(&mut input)) => {
            result.map_err(|_| "local Host opening request timed out")??
        }
    };
    let Some(open) = open else { return Ok(()) };
    if open.version != VERSION {
        return write_json(
            &mut output,
            &OpenReply::Error {
                message: "unsupported local Host protocol version".into(),
            },
        )
        .await;
    }
    let workspace = validate_workspace(&open.workspace);
    let cwd = match workspace {
        Ok(cwd) => cwd,
        Err(message) => return write_json(&mut output, &OpenReply::Error { message }).await,
    };
    if open.rpc.is_some() && (open.mini.is_some() || open.terminal.is_some()) {
        return write_json(
            &mut output,
            &OpenReply::Error {
                message: "local Host opening request mixes RPC and another mode".into(),
            },
        )
        .await;
    }
    if let Some(request) = open.mini {
        let (args, request) = request.into_run(args);
        let signal = lifetime.shutdown;
        let mut diagnostics = Vec::new();
        let result = {
            let run = crate::mini::execute(
                &home,
                args,
                &cwd,
                plugin_images,
                request,
                signal.clone(),
                |message| {
                    diagnostics.push(message);
                },
            );
            tokio::pin!(run);
            tokio::select! {
                _ = input.fill_buf() => {
                    signal.cancel();
                    let _ = run.await;
                    return Ok(());
                }
                result = &mut run => result,
            }
        };
        let (exit_code, text) = match result {
            Ok(text) => (0, text),
            Err(exit_code) => (exit_code, None),
        };
        return write_json(
            &mut output,
            &OpenReply::MiniFinished {
                exit_code,
                text,
                diagnostics,
            },
        )
        .await;
    }
    let (cwd, restored, local_user_shell) = match open.rpc {
        Some(request) => {
            let shell = request.local_user_shell;
            let (cwd, restored) = request.apply(&mut args, cwd).await;
            (cwd, restored, shell && args.resource_config.is_none() && args.resource_transition.is_none())
        }
        None => (cwd, None, false),
    };
    // The process cwd belongs to every session. Pass the effective workspace
    // explicitly, including when RPC restored it from another project.
    for directory in &mut args.extensions_dir {
        *directory = cwd.join(&*directory);
    }
    if let Some(terminal) = &open.terminal {
        args.mode = Mode::Text;
        args.tui_mode = if terminal.regular {
            crate::args::TuiMode::Regular
        } else {
            crate::args::TuiMode::Fullscreen
        };
        args.tui_footer = terminal.footer;
        args.theme = terminal.theme.clone();
        args.no_themes = terminal.no_themes;
    }
    // Run synchronous extension registration on the blocking pool rather than
    // `block_in_place` on a core worker. Core `block_in_place` nests with plugin
    // registration's own synchronous bridge and forces Tokio to permanently
    // spawn replacement worker threads per concurrent session open.
    let built = tokio::task::spawn_blocking({
        let home = home.clone();
        let args = args.clone();
        let cwd = cwd.clone();
        move || {
            let trusted = crate::session::resolve_project_trust_for(&home, &args, &cwd);
            let prepared = crate::session::prepare_host_extensions(
                &home,
                &args,
                &cwd,
                trusted,
                plugin_images,
                restored.as_ref(),
            )
            .map_err(|error| error.to_string())?;
            let resolved = crate::provider::resolve_with_extensions(
                &home,
                &args,
                &cwd,
                trusted,
                &prepared.extension_session,
            )
            .map_err(|error| error.to_string())?;
            let models = crate::provider::authenticated_catalog(&resolved);
            let rt = tokio::runtime::Handle::current();
            let (harness, events, context) = rt
                .block_on(crate::session::build_prepared(
                    &home,
                    &resolved,
                    &args,
                    &cwd,
                    trusted,
                    prepared,
                ))
                .map_err(|error| error.to_string())?;
            Ok::<_, String>((harness, events, context, models, resolved.theme))
        }
    })
    .await
    .map_err(|error| format!("session build task failed: {error}"))?;
    let (harness, events, context, models, theme) = match built {
        Ok(session) => session,
        Err(message) => return write_json(&mut output, &OpenReply::Error { message }).await,
    };
    if let Some(terminal) = open.terminal {
        if let Err(error) = write_json(&mut output, &OpenReply::TerminalOpened).await {
            retire_local_session(&harness, &context).await?;
            return Err(error);
        }
        return terminal::serve(
            &harness,
            &context,
            terminal,
            lifetime,
            (input, output),
            async |terminal| {
                Box::pin(crate::modes::interactive_with_terminal(
                    &harness,
                    Some(events),
                    &args,
                    models,
                    crate::modes::InteractiveStartup {
                        initial: None,
                        extra_messages: &[],
                        initial_images: Vec::new(),
                        theme: args.theme.as_deref().or(theme.as_deref()),
                        no_themes: args.no_themes,
                    },
                    &context,
                    crate::interactive_tui::InteractiveTerminal::Host(terminal),
                ))
                .await
            },
        )
        .await;
    }
    if let Some(message) = crate::session::dispatch_session_event_async(
        &context,
        rpi_plugin_sdk::EventTag::BeforeTuiStart,
    )
    .await
    {
        // The bridge exits as soon as it reads Error. Keep the rejection
        // private until a subsequent open can claim the transcript writer.
        retire_local_session(&harness, &context).await?;
        return write_json(&mut output, &OpenReply::Error { message }).await;
    }
    let opened = write_json(
        &mut output,
        &OpenReply::Opened {
            host_pid: std::process::id(),
            agent_id: uuid::Uuid::new_v4().to_string(),
            session_id: harness.session_id(),
        },
    )
    .await;
    // Keep the socket's write half alive through settlement so a client that
    // waits for EOF can reopen the same transcript after the writer is retired.
    let output = Arc::new(std::sync::Mutex::new(Some(output)));
    if opened.is_ok() {
        crate::modes::rpc_host_session(
            &harness,
            events,
            models,
            &context,
            home,
            lifetime,
            local_user_shell,
            (input, ArcSocketWriter(Arc::clone(&output))),
        )
        .await;
    }
    // Keep the socket write half open through writer retirement so a client
    // waiting for EOF observes lease release; then close it cleanly.
    retire_local_session(&harness, &context).await?;
    let half = output.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut half) = half {
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut half).await;
    }
    opened
}

pub(crate) async fn retire_local_session(
    harness: &rpi_harness::agent_harness::AgentHarness,
    context: &crate::session::ReloadContext,
) -> Result<(), String> {
    context.action_host.begin_auxiliary_shutdown();
    context.action_host.wait_auxiliary_shutdown().await?;
    harness
        .wait_for_idle()
        .await
        .map_err(|error| error.to_string())?;
    harness.close().await.map_err(|error| error.to_string())?;
    harness
        .retire_runtime_bindings()
        .await
        .map_err(|error| error.to_string())?;
    context.plugin_resources.close_for_local_host().await?;
    let storage = harness.session().storage();
    storage.drain().await;
    storage.release_writer_lease();
    Ok(())
}

fn validate_workspace(workspace: &Path) -> Result<PathBuf, String> {
    let cwd = workspace
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !workspace.is_absolute() || !cwd.is_dir() {
        return Err("local Host workspace must be an absolute directory".into());
    }
    Ok(cwd)
}

// The existing RPC writer calls this only on its blocking worker. The timeout
// lets it fail the transport if a disconnected or stalled client cannot drain it.
struct ArcSocketWriter(Arc<std::sync::Mutex<Option<OwnedWriteHalf>>>);

impl tokio::io::AsyncWrite for ArcSocketWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(w) => std::pin::Pin::new(w).poll_write(cx, buf),
            None => std::task::Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "socket closed"))),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(w) => std::pin::Pin::new(w).poll_flush(cx),
            None => std::task::Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(w) => std::pin::Pin::new(w).poll_shutdown(cx),
            None => std::task::Poll::Ready(Ok(())),
        }
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(
    input: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<T>, String> {
    crate::rpc::framing::read_frame(input)
        .await
        .map_err(|error| error.to_string())?
        .map(|frame| serde_json::from_slice(&frame).map_err(|error| error.to_string()))
        .transpose()
}

async fn write_json(
    output: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if bytes.len() >= crate::rpc::protocol::MAX_FRAME_BYTES {
        return Err("local Host request exceeds the RPC frame limit".into());
    }
    bytes.push(b'\n');
    timeout(WRITE_TIMEOUT, output.write_all(&bytes))
        .await
        .map_err(|_| "local Host write timed out".to_string())?
        .map_err(|error| error.to_string())
}

async fn run_mini_client(home: &AgentHome, area: &str, mut args: Args) -> Result<i32, String> {
    let workspace = std::env::current_dir().map_err(|error| error.to_string())?;
    crate::app::emit_startup_warnings(&args);
    let (file_text, images) = match crate::app::process_file_args(&args.file_args, &workspace) {
        Ok(files) => files,
        Err(message) => {
            eprintln!("error: {message}");
            return Ok(EXIT_USAGE);
        }
    };
    let input = crate::app::mini_input(&mut args, file_text, images);
    if input.prompts.is_empty() {
        return Ok(0);
    }
    let directory = host_directory(home, area)?;
    let (input_stream, mut output) = connect(area, &directory).await?.into_split();
    let mut input_stream = BufReader::new(input_stream);
    write_json(
        &mut output,
        &OpenSession {
            version: VERSION,
            workspace,
            mini: Some(Box::new(MiniRequest::new(args, input))),
            terminal: None,
            rpc: None,
        },
    )
    .await?;
    match read_json::<OpenReply>(&mut input_stream).await? {
        Some(OpenReply::MiniFinished { exit_code, text, diagnostics }) => {
            for message in diagnostics {
                eprintln!("{}", rpi_tui::ansi::sanitize_terminal_text(&message));
            }
            if let Some(text) = text {
                crate::mini::print_text(text);
            }
            Ok(exit_code)
        }
        Some(OpenReply::Error { message }) => Err(message),
        Some(OpenReply::TerminalOpened | OpenReply::Opened { .. }) => Err("local Host returned a session for a Mini run".into()),
        None => Err("local Host closed before returning a Mini result. Check that the area's running Host supports --mini".into()),
    }
}

async fn run_client(home: &AgentHome, area: &str, args: &Args) -> Result<i32, String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("rpi --host requires a terminal".into());
    }
    let workspace = std::env::current_dir().map_err(|error| error.to_string())?;
    let directory = host_directory(home, area)?;
    let (input, mut output) = connect(area, &directory).await?.into_split();
    let mut input = BufReader::new(input);
    write_json(
        &mut output,
        &OpenSession {
            version: VERSION,
            workspace,
            mini: None,
            terminal: Some(terminal::TerminalRequest::new(args)),
            rpc: None,
        },
    )
    .await?;
    let opened = timeout(Duration::from_secs(90), read_json::<OpenReply>(&mut input))
        .await
        .map_err(|_| "local Host session startup timed out")??;
    match opened {
        Some(OpenReply::TerminalOpened) => terminal::attach(input, output).await,
        Some(OpenReply::Error { message }) => Err(message),
        _ => Err(format!("Host area {area:?} did not open a native terminal session. Restart the area if it is running an earlier rpi version.")),
    }
}

#[cfg(test)]
mod tests {
    use super::{socket_path, valid_area};
    use std::os::unix::net::SocketAddr;

    #[test]
    fn long_host_directories_fall_back_to_a_bindable_short_socket() {
        let root = tempfile::Builder::new()
            .prefix("rh-long-")
            .tempdir_in("/tmp")
            .unwrap();
        let long = root.path().join("d".repeat(80));
        std::fs::create_dir_all(&long).unwrap();
        let directory = long.canonicalize().unwrap();
        assert!(SocketAddr::from_pathname(directory.join("rpc.sock")).is_err());

        let socket = socket_path(&directory).unwrap();
        assert!(socket.starts_with("/tmp"));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        drop(listener);
        std::fs::remove_file(&socket).unwrap();

        let short_dir = root.path().canonicalize().unwrap();
        assert_eq!(socket_path(&short_dir).unwrap(), short_dir.join("rpc.sock"));
    }

    #[test]
    fn area_names_follow_the_documented_grammar() {
        for valid in ["default", "work", "a", "0", "team-1_x", &"a".repeat(32)] {
            assert!(valid_area(valid), "{valid}");
        }
        for invalid in [
            "",
            "Work",
            "work.1",
            "-work",
            "_work",
            "a/b",
            "工作",
            &"a".repeat(33),
        ] {
            assert!(!valid_area(invalid), "{invalid}");
        }
    }
}
