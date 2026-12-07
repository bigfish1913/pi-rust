//! One local process per area serves TUI sessions and one-shot Mini runs.
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rpi_harness::agent_harness::AgentLane;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;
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
pub(crate) const STATUS_COMMAND: &str = "__rpi_local_host_status";
const POLICY_ENV: &str = "RPI_LOCAL_HOST_POLICY";
const DEFAULT_AREA: &str = "default";
const VERSION: u32 = 1;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const DEFAULT_MAX_AGENTS: usize = 32;
// Each active session keeps one Tokio blocking worker for its RPC writer.
// Leave at least half of the default 512-worker pool for other work.
const MAX_CONFIGURED_AGENTS: usize = 256;
const MAX_CAPACITY_REJECTIONS: usize = 8;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct HostConfig {
    default_area: Option<String>,
    areas: BTreeMap<String, AreaConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct AreaConfig {
    provider: Option<String>,
    model: Option<String>,
    tools: Option<Vec<String>>,
    max_agents: Option<usize>,
    idle_timeout_seconds: u32,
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
#[serde(deny_unknown_fields)]
struct OpenSession {
    version: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    status: bool,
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
    Status {
        current: usize,
    },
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
    let config = match host_config(&home) {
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

pub(crate) async fn run_daemon_command(args: &[String]) -> i32 {
    if args.len() > 1 {
        return EXIT_USAGE;
    }
    let requested = args.first().map(String::as_str);
    if !check_area(requested) {
        return EXIT_USAGE;
    }
    let home = AgentHome::process();
    let config = match host_config(&home) {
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

fn policy_path() -> Option<PathBuf> {
    std::env::var_os(POLICY_ENV).map(PathBuf::from)
}

fn host_config(home: &AgentHome) -> Result<HostConfig, String> {
    if policy_path().is_some() {
        Ok(HostConfig::default())
    } else {
        HostConfig::load(home)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesktopPolicy {
    max_agents: usize,
    idle_timeout_seconds: u32,
}

fn desktop_policy(path: &Path) -> Result<DesktopPolicy, String> {
    if !path.is_absolute() {
        return Err("desktop Host policy path must be absolute".into());
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(DesktopPolicy {
                max_agents: MAX_CONFIGURED_AGENTS,
                idle_timeout_seconds: 0,
            });
        }
        Err(error) => return Err(error.to_string()),
    };
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("desktop Host policy must be a regular file".into());
    }
    let mut data = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| error.to_string())?;
    let policy: DesktopPolicy =
        serde_json::from_slice(&data).map_err(|_| "invalid desktop Host policy")?;
    if data.len() as u64 > MAX_CONFIG_BYTES
        || !(1..=MAX_CONFIGURED_AGENTS).contains(&policy.max_agents)
    {
        return Err("invalid desktop Host capacity".into());
    }
    Ok(policy)
}

pub(crate) async fn run_status_command(args: &[String]) -> i32 {
    let [area] = args else { return EXIT_USAGE };
    if !check_area(Some(area)) || policy_path().is_none() {
        return EXIT_USAGE;
    }
    let result = async {
        let directory = host_directory(&AgentHome::process(), area)?;
        let current = match UnixStream::connect(directory.join("rpc.sock")).await {
            Ok(mut stream) => {
                check_peer(&stream).map_err(|error| error.to_string())?;
                write_json(
                    &mut stream,
                    &OpenSession {
                        version: VERSION,
                        status: true,
                        workspace: PathBuf::new(),
                        mini: None,
                        terminal: None,
                        rpc: None,
                    },
                )
                .await?;
                let mut stream = BufReader::new(stream);
                match timeout(WRITE_TIMEOUT, read_json::<OpenReply>(&mut stream))
                    .await
                    .map_err(|_| "desktop Host status timed out")??
                {
                    Some(OpenReply::Status { current }) => current,
                    _ => return Err("desktop Host returned an invalid status".into()),
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                0
            }
            Err(error) => return Err(error.to_string()),
        };
        println!("{{\"current\":{current}}}");
        Ok(0)
    }
    .await;
    exit_code(result)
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
    let base = match policy_path() {
        Some(path) if path.is_absolute() => {
            use sha2::{Digest, Sha256};
            let hash = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
            root.join(format!("work-{}", &hash[..12]))
        }
        Some(_) => return Err("desktop Host policy path must be absolute".into()),
        None => root.join("local-host-v1"),
    };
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
            "local Host directory must be private: {}",
            directory.display()
        ));
    }
    Ok(())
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
    let socket = directory.join("rpc.sock");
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
                        let _ = daemon.wait().await;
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
    let policy_path = policy_path();
    let args = Args {
        mode: Mode::Rpc,
        session_dir: (policy_path.is_none() && area != DEFAULT_AREA)
            .then(|| directory.join("sessions")),
        provider: profile.and_then(|config| config.provider.clone()),
        model: profile.and_then(|config| config.model.clone()),
        tools: profile.and_then(|config| config.tools.clone()),
        ..crate::args::parse_args(&[])
    };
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
    let socket = directory.join("rpc.sock");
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
    let listener = UnixListener::bind(&socket)
        .map_err(|error| format!("could not bind local Host socket: {error}"))?;
    let max_agents = profile
        .and_then(|config| config.max_agents)
        .unwrap_or(DEFAULT_MAX_AGENTS);
    let idle_timeout = profile
        .filter(|config| config.idle_timeout_seconds != 0)
        .map(|config| Duration::from_secs(u64::from(config.idle_timeout_seconds)));
    let plugin_images = Arc::new(rpi_extensions::SharedPluginImages::default());
    let capacity = Arc::new(Semaphore::new(MAX_CONFIGURED_AGENTS));
    let rejections = Arc::new(Semaphore::new(MAX_CAPACITY_REJECTIONS));
    loop {
        let (stream, _) = match listener.accept().await {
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
            Err(error) => return Err(error.to_string()),
        };
        if check_peer(&stream).is_err() {
            continue;
        }
        let admission = policy_path.as_deref().map(desktop_policy).transpose();
        let (limit, idle, error) = match admission {
            Ok(Some(policy)) => (
                policy.max_agents,
                (policy.idle_timeout_seconds != 0)
                    .then(|| Duration::from_secs(u64::from(policy.idle_timeout_seconds))),
                None,
            ),
            Ok(None) => (max_agents, idle_timeout, None),
            Err(error) => (0, None, Some(error)),
        };
        let current = MAX_CONFIGURED_AGENTS - capacity.available_permits();
        let permit = (current < limit)
            .then(|| Arc::clone(&capacity).try_acquire_owned().ok())
            .flatten();
        if let Some(permit) = permit {
            let home = home.clone();
            let args = args.clone();
            let plugin_images = plugin_images.clone();
            let capacity = capacity.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(error) =
                    serve_session(stream, home, args, idle, plugin_images, capacity).await
                {
                    tracing::debug!(%error, "local Host connection ended");
                }
            });
        } else if let Ok(permit) = Arc::clone(&rejections).try_acquire_owned() {
            let message =
                error.unwrap_or_else(|| format!("Host area {area:?} is full (maxAgents: {limit})"));
            let capacity = capacity.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let (input, mut output) = stream.into_split();
                let mut input = BufReader::new(input);
                if let Ok(Ok(Some(request))) =
                    timeout(WRITE_TIMEOUT, read_json::<OpenSession>(&mut input)).await
                {
                    let reply = if request.status && request.version == VERSION {
                        OpenReply::Status {
                            current: MAX_CONFIGURED_AGENTS - capacity.available_permits(),
                        }
                    } else {
                        OpenReply::Error { message }
                    };
                    let _ = write_json(&mut output, &reply).await;
                }
            });
        }
    }
}

async fn serve_session(
    stream: UnixStream,
    home: AgentHome,
    mut args: Args,
    idle_timeout: Option<Duration>,
    plugin_images: Arc<rpi_extensions::SharedPluginImages>,
    capacity: Arc<Semaphore>,
) -> Result<(), String> {
    let (input, mut output) = stream.into_split();
    let mut input = BufReader::new(input);
    // A startup probe is allowed to disconnect without allocating a session.
    let Some(open) = timeout(WRITE_TIMEOUT, read_json::<OpenSession>(&mut input))
        .await
        .map_err(|_| "local Host opening request timed out")??
    else {
        return Ok(());
    };
    if open.version != VERSION {
        return write_json(
            &mut output,
            &OpenReply::Error {
                message: "unsupported local Host protocol version".into(),
            },
        )
        .await;
    }
    if open.status {
        return write_json(
            &mut output,
            &OpenReply::Status {
                current: MAX_CONFIGURED_AGENTS - capacity.available_permits() - 1,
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
        let signal = CancellationToken::new();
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
    let (cwd, restored) = match open.rpc {
        Some(request) => request.apply(&mut args, cwd).await,
        None => (cwd, None),
    };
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
    let built = async {
        let trusted = crate::session::resolve_project_trust_for(&home, &args, &cwd);
        // Native registration may synchronously call back into the Tokio runtime.
        let prepared = tokio::task::block_in_place(|| {
            crate::session::prepare_host_extensions(
                &home,
                &args,
                &cwd,
                trusted,
                plugin_images,
                restored.as_ref(),
            )
        })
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
        let (harness, events, context) =
            crate::session::build_prepared(&home, &resolved, &args, &cwd, trusted, prepared)
                .await
                .map_err(|error| error.to_string())?;
        Ok::<_, String>((harness, events, context, models, resolved.theme))
    }
    .await;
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
            idle_timeout,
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
    let output = Arc::new(output);
    if opened.is_ok() {
        crate::modes::rpc_host_session(
            &harness,
            events,
            models,
            &context,
            home,
            idle_timeout,
            (input, SocketWriter(output.clone())),
        )
        .await;
    }
    retire_local_session(&harness, &context).await?;
    opened
}

async fn retire_local_session(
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
struct SocketWriter(Arc<OwnedWriteHalf>);

impl Write for SocketWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        tokio::runtime::Handle::current().block_on(async {
            timeout(WRITE_TIMEOUT, async {
                loop {
                    self.0.writable().await?;
                    match self.0.try_write(bytes) {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                        result => return result,
                    }
                }
            })
            .await?
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
            status: false,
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
                eprintln!("{message}");
            }
            if let Some(text) = text {
                crate::mini::print_text(text);
            }
            Ok(exit_code)
        }
        Some(OpenReply::Error { message }) => Err(message),
        Some(OpenReply::TerminalOpened | OpenReply::Opened { .. } | OpenReply::Status { .. }) => Err("local Host returned a session for a Mini run".into()),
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
            status: false,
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
    use super::valid_area;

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
