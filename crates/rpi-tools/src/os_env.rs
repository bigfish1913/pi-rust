//! Mirrors `packages/agent/src/harness/env/nodejs.ts` — `NodeExecutionEnv` →
//! `OsExecutionEnv`. Real-filesystem + real-process backend via `tokio::fs` +
//! `tokio::process`.
//!
//! Path resolution (\[`resolvePath`\]): tilde (`~`/`~/`, `~\` on Windows),
//! `file://` URL (parse failure silently keeps the literal string), absolute
//! → `canonicalize`-style normalize, relative → `cwd.join`. No env-var or
//! `~user` expansion. No symlink resolution (that's `canonical_path`).
//!
//! Shell detection (\[`getShellConfig`\]): explicit override → `RPI_BASH_PATH`
//! → Windows git-bash probe (`ProgramFiles\Git\bin\bash.exe`,
//! `ProgramFiles(x86)\…`, the install root of `git.exe` on PATH) →
//! `where bash.exe` minus WSL → POSIX `/bin/bash` → `which bash` →
//! `/bin/sh` fallback (POSIX only). **No cmd.exe fallback** on Windows —
//! failure is `ExecutionError::ShellUnavailable`. Legacy WSL bash
//! (`System32\bash.exe`) keeps its `bash -s` stdin transport, but discovery
//! never selects it and an explicit WSL path is refused.
//!
//! **WSL bash is deliberately not used**: the `System32\bash.exe` stub either
//! fails because no distro is installed (exit 1, message written in UTF-16LE,
//! which decodes as garbage) or runs commands inside Linux, where the caller's
//! `G:\...` cwd does not exist. An explicit `RPI_BASH_PATH` /
//! `with_shell_path` pointing at WSL is rejected rather than silently
//! accepted.
//!
//! Windows Bash defaults to `LANG=C.UTF-8` and honors explicit locale values.
//! Output that is not UTF-8 still falls back to the console code page.
//!
//! Kill tree: Windows terminates the shell's job object, falling back to
//! `taskkill /F /T /PID`; POSIX `kill -PG` (process group, since the child is
//! spawned as its own group leader) with fallback to `kill -PID`. Best-effort,
//! errors swallowed.
//!
//! `exec` abort+timeout bracketing (plan §5.4): the spawn is `tokio::select!`-ed
//! against the cancellation token and `tokio::time::timeout`. Resolution
//! priority: callbackError → timeout → aborted → exit-code-from-success.
//! `cleanup()` kills tracked child pids best-effort.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::env::{
    check_cancel_exec, check_cancel_file, ExecutionEnv, FileContent, FileInfo, FileKind,
    FileSystem, Shell, ShellExecOptions, ShellOutput, WriterLease,
};
use crate::error::{
    io_to_file_error, ExecutionError, ExecutionErrorCode, FileError, FileErrorCode,
};
use crate::file_mutation_queue::{MutatingEnv, MutationQueueRegistry};

/// Max timeout in ms (Int32 max). Mirrors `MAX_TIMEOUT_MS`.
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
/// Max timeout in seconds. Mirrors `MAX_TIMEOUT_SECONDS`.
const MAX_TIMEOUT_SECONDS: f64 = 2_147_483.647;
/// Grace period after child exit for trailing stdio. Mirrors
/// `EXIT_STDIO_GRACE_MS`.
const EXIT_STDIO_GRACE_MS: u64 = 100;

/// Non-interactive defaults for every spawned shell. A tool call has no
/// terminal the user can answer: `git` with no credential helper opens
/// `/dev/tty` directly for `Username for 'https://…':`, bypassing the piped
/// stdin/stdout/stderr (and the deliberate stdin-close in `exec`). That writes
/// over the TUI frame as text the editor never owned — so it cannot be selected
/// or deleted — and blocks the child until the timeout. Failing fast instead
/// turns it into an ordinary, capturable stderr error.
///
/// These are *defaults*, not a policy lock: they are applied before the
/// inherit loop and before `shell_env` / per-call `env`, so an explicit host
/// export, `with_shell_env`, or `ShellExecOptions::env` still opts back in.
/// This is deliberately narrower than the managed-install `harden_git_env`
/// (which also isolated git config): here the user's own git config and
/// credential helpers must keep working.
const NON_INTERACTIVE_SHELL_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "Never"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

/// Env var that pins the Bash executable on Windows. Checked before any
/// discovery so a host can point every session at one known-good Git Bash (a
/// portable/GitHub-Desktop install, or a custom drive). A value that does not
/// exist, or that names the WSL stub, is an error — never a silent fallback.
pub const BASH_PATH_ENV: &str = "RPI_BASH_PATH";

/// How the command is fed to the shell. Mirrors `commandTransport`.
#[derive(Clone, Copy, Debug)]
enum CommandTransport {
    /// Program and complete argv, with no shell or script argument.
    Direct,
    /// Append the command as the last argv element (`bash -c <cmd>`).
    Argv,
    /// Pipe the command to the shell's stdin (`bash -s`).
    Stdin,
}

/// Resolved shell config. Mirrors `ShellConfig`.
#[derive(Debug)]
struct ShellConfig {
    shell: PathBuf,
    args: Vec<String>,
    transport: CommandTransport,
}

mod append;
mod read;

/// The open lock file is the storage-level ownership capability.
struct OsWriterLease {
    file: std::fs::File,
    fence: u64,
}

#[cfg(unix)]
impl Drop for OsWriterLease {
    fn drop(&mut self) {
        // A child in the fork-to-exec window can still share this open file
        // description. Unlock even if closing our descriptor is insufficient.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

impl WriterLease for OsWriterLease {
    fn verify_fence(&self) -> Result<(), FileError> {
        let mut probe = self
            .file
            .try_clone()
            .map_err(|error| io_to_file_error(error, Some("writer lease fence")))?;
        probe
            .seek(SeekFrom::Start(0))
            .map_err(|error| io_to_file_error(error, Some("writer lease fence")))?;
        let mut contents = String::new();
        probe
            .read_to_string(&mut contents)
            .map_err(|error| io_to_file_error(error, Some("writer lease fence")))?;
        let current = contents.trim().parse::<u64>().map_err(|error| {
            FileError::new(
                FileErrorCode::Unknown,
                format!("invalid persisted writer lease fence: {error}"),
            )
        })?;
        if current != self.fence {
            return Err(FileError::new(
                FileErrorCode::PermissionDenied,
                "writer lease fence changed; reopen the session",
            ));
        }
        Ok(())
    }
}

/// Environment variables the **host** sets for its own runtime plumbing, which
/// must not be handed to a shell it spawns.
///
/// A spawned shell is a child process, so anything inherited reaches whatever
/// that shell runs — including another `rpi`. `RPI_SESSION_ID` names the session
/// *this process* serves, which is meaningless (and actively misleading) in a
/// descendant: the child would either report the parent's session or, seeing the
/// variable already present, refuse to publish its own. Both are wrong answers,
/// and neither is visible from the child.
///
/// This is only the host's own half. An *extension* can publish variables with
/// the same hazard, and it declares them itself; [`is_host_private_env`] is the
/// function that answers the full question. Use it rather than reading this
/// slice, or an extension's channel will be missed — which is precisely the bug
/// that let `LANGFUSE_PI_PARENT_*` through.
pub const HOST_PRIVATE_ENV: &[&str] = &[rpi_plugin_sdk::SESSION_ID_ENV];

/// Whether `name` must not be inherited by a spawned shell.
///
/// Two sources, because the variables come from two places:
///
/// - [`HOST_PRIVATE_ENV`] — the host's own plumbing.
/// - [`rpi_plugin_sdk::SUBAGENT_PARENT_ENV`] — the family an *extension*
///   declares for subagent nesting. An inherited copy makes a plain `rpi` started
///   from inside `bash` adopt its ancestor's trace, hang its root off the
///   ancestor's root span, and call itself `Subagent Turn` instead of opening its
///   own trace. A launcher that sets these on the child *it* starts is the
///   supported nesting path, so this is about not *inheriting* them, not about
///   forbidding the names.
///
/// The extension family is consulted **as the SDK's slice**, never as names
/// restated here. Restating them is what the previous version did, and it is
/// how the channel re-leaked when the plugin renamed them: the list went on
/// matching a name nobody set. Going through the constant means a rename is a
/// compile error, and a newly added family member is excluded automatically.
pub fn is_host_private_env(name: &str) -> bool {
    HOST_PRIVATE_ENV.contains(&name) || rpi_plugin_sdk::SUBAGENT_PARENT_ENV.contains(&name)
}

/// Real-OS `ExecutionEnv`. Clone shares the tracked-pid set + registry.
pub struct OsExecutionEnv {
    cwd: PathBuf,
    shell_path: Option<PathBuf>,
    shell_env: Option<HashMap<String, String>>,
    /// None preserves legacy process inheritance. Some is a closed, immutable
    /// per-Agent baseline (including HOME for file-path expansion).
    environment: Option<HashMap<String, String>>,
    active_pids: Arc<Mutex<HashSet<u32>>>,
    registry: Arc<MutationQueueRegistry>,
}

impl OsExecutionEnv {
    pub fn new() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            shell_path: None,
            shell_env: None,
            environment: None,
            active_pids: Arc::new(Mutex::new(HashSet::new())),
            registry: Arc::new(MutationQueueRegistry::new()),
        }
    }

    pub fn with_cwd(cwd: PathBuf) -> Self {
        Self {
            cwd,
            shell_path: None,
            shell_env: None,
            environment: None,
            active_pids: Arc::new(Mutex::new(HashSet::new())),
            registry: Arc::new(MutationQueueRegistry::new()),
        }
    }

    pub fn with_shell_path(mut self, shell_path: PathBuf) -> Self {
        self.shell_path = Some(shell_path);
        self
    }

    pub fn with_shell_env(mut self, env: HashMap<String, String>) -> Self {
        self.shell_env = Some(env);
        self
    }

    /// Replace process environment inheritance with an explicit frozen baseline.
    /// Unlike `with_shell_env`, absent keys never fall back to process globals.
    /// Private host channels remain excluded; explicit shell/per-call overlays
    /// retain their existing semantics. Hosts must supply an absolute shell path
    /// as well when shell discovery must not consult ambient PATH.
    pub fn with_environment(mut self, environment: HashMap<String, String>) -> Self {
        self.environment = Some(environment);
        self
    }

    /// Whether process inheritance and ambient HOME fallback are disabled.
    pub fn has_explicit_environment(&self) -> bool {
        self.environment.is_some()
    }

    /// Resolve a path (tilde, file://, absolute/relative) against `cwd`. Pure.
    fn resolve_path(&self, path: &str) -> PathBuf {
        let cwd = &self.cwd;
        let home = || match &self.environment {
            Some(environment) => environment
                .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .cloned()
                .unwrap_or_default(),
            None => home_dir_string(),
        };
        let mut p = path.to_string();
        // Tilde expansion (literal only). A missing HOME in a closed baseline
        // leaves the tilde literal; it must not turn `~/x` into `/x` or consult
        // another Agent's ambient home directory.
        if p == "~" {
            let home = home();
            if self.environment.is_none() || !home.is_empty() {
                p = home;
            }
        } else if let Some(rest) = p.strip_prefix("~/") {
            let home = home();
            if self.environment.is_none() || !home.is_empty() {
                p = format!("{home}/{rest}");
            }
        } else if cfg!(windows) {
            if let Some(rest) = p.strip_prefix("~\\") {
                let home = home();
                if self.environment.is_none() || !home.is_empty() {
                    p = format!("{home}\\{rest}");
                }
            }
        }
        // file:// URL → path. Parse failure silently keeps the literal.
        if p.starts_with("file://") {
            if let Some(local) = file_url_to_path(&p) {
                p = local;
            }
        }
        let pb = PathBuf::from(&p);
        if pb.is_absolute() {
            normalize_absolute(&pb)
        } else {
            normalize_absolute(&cwd.join(pb))
        }
    }

    /// Detect + return the shell config, or `ShellUnavailable`. Mirrors
    /// `getShellConfig`.
    ///
    /// Precedence on Windows: host-configured `shellPath` (settings /
    /// `with_shell_path`) → `RPI_BASH_PATH` → auto-discovery. A configured
    /// path is validated here, so a WSL launcher or a missing file fails with
    /// an actionable error instead of falling back to discovery.
    async fn get_shell_config(&self) -> Result<ShellConfig, ExecutionError> {
        // Explicit override. Shell discovery happens on the hot path immediately
        // before spawning a command. Keep this probe synchronous: putting a
        // `tokio::fs` metadata future here can queue work on Tokio's blocking
        // pool and leave a tool run waiting before it has even created a child.
        if let Some(sp) = &self.shell_path {
            return validate_bash_path(sp, "Configured shellPath").map(bash_shell_config);
        }
        // Windows probe.
        #[cfg(windows)]
        {
            windows_probe_bash().await
        }
        // POSIX.
        #[cfg(not(windows))]
        {
            if std::path::Path::new("/bin/bash").is_file() {
                return Ok(bash_shell_config(PathBuf::from("/bin/bash")));
            }
            // `which bash` fallback.
            if let Some(found) =
                run_command("which", &["bash"], std::time::Duration::from_millis(5000)).await
            {
                let trimmed = found.trim();
                if !trimmed.is_empty() && std::path::Path::new(trimmed).is_file() {
                    return Ok(bash_shell_config(PathBuf::from(trimmed)));
                }
            }
            // sh fallback.
            Ok(bash_shell_config(PathBuf::from("sh")))
        }
    }
}

impl Default for OsExecutionEnv {
    fn default() -> Self {
        Self::new()
    }
}

fn home_dir_string() -> String {
    dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn normalize_absolute(p: &Path) -> PathBuf {
    // std::path doesn't expose ".."/"." collapse without canonicalize (which
    // hits the FS). Rebuild component-by-component.
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn file_url_to_path(url: &str) -> Option<String> {
    // Minimal file:// → path conversion. Handles `file:///abs/path` and
    // Windows `file:///C:/...`. Parse failure → None (caller keeps literal).
    let rest = url.strip_prefix("file://")?;
    if let Some(drive_rest) = rest.strip_prefix('/') {
        // `/C:/...` (Windows drive) or `/abs/path`.
        if drive_rest.len() >= 2 && drive_rest.as_bytes()[1] == b':' {
            return Some(drive_rest.to_string());
        }
        return Some(format!("/{}", drive_rest));
    }
    Some(rest.to_string())
}

fn bash_shell_config(shell: PathBuf) -> ShellConfig {
    if is_legacy_wsl_bash_path(&shell) {
        ShellConfig {
            shell,
            args: vec!["-s".to_string()],
            transport: CommandTransport::Stdin,
        }
    } else {
        ShellConfig {
            shell,
            args: vec!["-c".to_string()],
            transport: CommandTransport::Argv,
        }
    }
}

fn is_legacy_wsl_bash_path(p: &Path) -> bool {
    let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    s.ends_with("\\windows\\system32\\bash.exe") || s.ends_with("\\windows\\sysnative\\bash.exe")
}

/// Check an explicitly configured bash path. Refusing WSL and missing files
/// here keeps the failure at the configuration seam instead of surfacing as a
/// garbled command result later.
fn validate_bash_path(path: &Path, source: &str) -> Result<PathBuf, ExecutionError> {
    if is_legacy_wsl_bash_path(path) {
        return Err(ExecutionError::new(
            ExecutionErrorCode::ShellUnavailable,
            format!(
                "{source} points at the WSL launcher ({}). The bash tool needs Git Bash \
                 (or another MSYS2/Cygwin bash) so Windows paths and the host cwd work; \
                 point {BASH_PATH_ENV} at e.g. C:\\Program Files\\Git\\bin\\bash.exe.",
                path.display()
            ),
        ));
    }
    if !path.is_file() {
        return Err(ExecutionError::new(
            ExecutionErrorCode::ShellUnavailable,
            format!("{source} not found: {}", path.display()),
        ));
    }
    Ok(path.to_path_buf())
}

/// Git for Windows install roots from the usual locations. Kept separate from
/// the PATH probe so a machine with Git in `D:\Git` (nothing in
/// `%ProgramFiles%`) is still covered.
#[cfg(windows)]
fn windows_git_install_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |root: PathBuf| {
        if !roots.contains(&root) {
            roots.push(root);
        }
    };
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(var) {
            push(PathBuf::from(base).join("Git"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        // Per-user Git installs (`git update` and some installers).
        push(PathBuf::from(local).join("Programs").join("Git"));
    }
    roots
}

/// The install root implied by a `git.exe` path:
/// `<root>\cmd\git.exe`, `<root>\bin\git.exe`, or
/// `<root>\mingw64\bin\git.exe`.
#[cfg_attr(not(windows), allow(dead_code))]
fn git_install_root(git_exe: &Path) -> Option<PathBuf> {
    let dir = git_exe.parent()?;
    let dir_name = dir.file_name()?.to_string_lossy().to_ascii_lowercase();
    if dir_name == "cmd" {
        return dir.parent().map(Path::to_path_buf);
    }
    if dir_name == "bin" {
        let parent = dir.parent()?;
        if matches!(
            parent
                .file_name()?
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_str(),
            "mingw64" | "mingw32"
        ) {
            return parent.parent().map(Path::to_path_buf);
        }
        return Some(parent.to_path_buf());
    }
    None
}

#[cfg(windows)]
fn git_bash_at(root: &Path) -> Option<PathBuf> {
    [
        root.join("bin").join("bash.exe"),
        root.join("usr").join("bin").join("bash.exe"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// Locate a Windows bash. Order: explicit `RPI_BASH_PATH`, known Git install
/// roots, the install root of `git.exe` on PATH (covers custom drives), then
/// `where bash.exe` with every WSL launcher skipped. There is no cmd.exe
/// fallback: nothing found is `ShellUnavailable`.
#[cfg(windows)]
async fn windows_probe_bash() -> Result<ShellConfig, ExecutionError> {
    if let Some(raw) = std::env::var_os(BASH_PATH_ENV) {
        let raw = raw.to_string_lossy();
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::ShellUnavailable,
                format!(
                    "{BASH_PATH_ENV} is set but empty; point it at Git Bash \
                     (e.g. C:\\Program Files\\Git\\bin\\bash.exe)."
                ),
            ));
        }
        return validate_bash_path(Path::new(raw), BASH_PATH_ENV).map(bash_shell_config);
    }

    let roots = windows_git_install_roots();
    if let Some(shell) = roots.iter().find_map(|root| git_bash_at(root)) {
        return Ok(bash_shell_config(shell));
    }

    // Portable installs may expose only their `cmd\` directory on PATH.
    if let Some(found) = run_command(
        "where",
        &["git.exe"],
        std::time::Duration::from_millis(5000),
    )
    .await
    {
        let shell = found
            .lines()
            .filter_map(|line| git_install_root(Path::new(line.trim())))
            .filter(|root| !roots.contains(root))
            .find_map(|root| git_bash_at(&root));
        if let Some(shell) = shell {
            return Ok(bash_shell_config(shell));
        }
    }

    // `where bash.exe` — first non-WSL candidate. On a stock machine the only
    // hit is System32\bash.exe (WSL), which is exactly what must not be used.
    if let Some(found) = run_command(
        "where",
        &["bash.exe"],
        std::time::Duration::from_millis(5000),
    )
    .await
    {
        for line in found.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(line);
            if candidate.is_file() && !is_legacy_wsl_bash_path(&candidate) {
                return Ok(bash_shell_config(candidate));
            }
        }
    }

    Err(ExecutionError::new(
        ExecutionErrorCode::ShellUnavailable,
        format!(
            "bash not found. Install Git for Windows \
             (https://git-scm.com/download/win), or set {BASH_PATH_ENV} to its \
             bin\\bash.exe. The WSL launcher (C:\\Windows\\System32\\bash.exe) is not \
             supported: it cannot run Windows-path commands in the host cwd."
        ),
    ))
}

/// Run a quick command, capture stdout, with a timeout. Mirrors `runCommand`
/// (used only by shell detection). Returns `None` on spawn failure / timeout /
/// empty stdout.
async fn run_command(cmd: &str, args: &[&str], timeout: std::time::Duration) -> Option<String> {
    let mut command = tokio::process::Command::new(cmd);
    command.args(args);
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::null());
    command.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        // Hide the console window for the probe.
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let child = command.spawn().ok()?;
    let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        _ => return None,
    };
    if !out.status.success() {
        return None;
    }
    // `where` prints paths in the console code page (e.g. a Chinese user name).
    let s = crate::output_decode::decode_output(&out.stdout);
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}

/// One job object per running shell, by root pid. `taskkill /T` walks parent
/// pids, and an MSYS shell's children are not on that chain: `sleep` under Git
/// Bash outlives it. Job membership is inherited by every descendant.
///
/// Kill-on-close is armed only when killing, so whatever a command leaves
/// running on purpose keeps running after it ends normally.
#[cfg(windows)]
mod shell_jobs {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    use win32job::{ExtendedLimitInfo, Job};

    static JOBS: LazyLock<Mutex<HashMap<u32, Job>>> = LazyLock::new(Default::default);

    /// Put a shell spawned with `CREATE_SUSPENDED` in its own job, then let it
    /// run: no descendant can start outside the job. A shell that gets no job
    /// still runs, and cancelling it falls back to `taskkill`.
    pub fn start(pid: u32, process: std::os::windows::io::RawHandle) -> Result<(), String> {
        if let Ok(job) = Job::create() {
            if job.assign_process(process as isize).is_ok() {
                JOBS.lock().unwrap().insert(pid, job);
            }
        }
        rpi_plugin_sdk::process::resume_child(pid)
    }

    /// End every process in `pid`'s job: arm kill-on-close, then drop the only
    /// handle. False when `pid` has no job or arming failed.
    pub fn terminate(pid: u32) -> bool {
        let Some(job) = JOBS.lock().unwrap().remove(&pid) else {
            return false;
        };
        let mut info = ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        job.set_extended_limit_info(&info).is_ok()
    }

    pub fn forget(pid: u32) {
        JOBS.lock().unwrap().remove(&pid);
    }
}

/// Wait for one owned child, retaining Tokio's cancellation-safe wait semantics.
/// On macOS a missed SIGCHLD must not strand a shell or a Host worker.
/// The fallback uses a shared timer independent of the caller's Tokio drivers.
pub async fn wait_for_child(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(target_os = "macos")]
    {
        // A missed SIGCHLD wakeup can leave a shared Host holding the session
        // writer even after timeout or cancellation. Recheck only our child.
        loop {
            tokio::select! {
                status = child.wait() => return status,
                () = futures_timer::Delay::new(std::time::Duration::from_millis(500)) => {
                    if let Some(status) = child.try_wait()? {
                        return Ok(status);
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    child.wait().await
}

// A tool or harness can drop exec before its cancellation branch is polled.
// Own the process group until wait() has actually reaped the shell. The guard
// must be synchronous: Drop runs while the async execution future is unwinding.
struct ShellProcessGuard {
    pid: Option<u32>,
    active: Arc<Mutex<HashSet<u32>>>,
}
impl ShellProcessGuard {
    fn finish(&mut self) {
        if let Some(pid) = self.pid.take() {
            #[cfg(windows)]
            shell_jobs::forget(pid);
            self.active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&pid);
        }
    }
}
impl Drop for ShellProcessGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            #[cfg(unix)]
            {
                use nix::sys::signal::{kill, Signal};
                use nix::unistd::Pid;
                // Every shell is spawned into its own process group. No
                // unrelated session or successful background command is killed.
                let _ = kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL);
            }
            #[cfg(windows)]
            shell_jobs::terminate(pid);
            self.finish();
        }
    }
}

/// Kill a process tree. Windows: the shell's job object, else
/// `taskkill /F /T /PID`. POSIX: `kill -PG` with fallback to `kill -PID`.
/// Best-effort, errors swallowed.
async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        if shell_jobs::terminate(pid) {
            return;
        }
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let mut cmd = tokio::process::Command::new("taskkill");
        cmd.args(&["/F", "/T", "/PID", &pid.to_string()]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        // Wait for taskkill itself to finish. Spawning it fire-and-forget lets
        // the shell's `child.wait()` race the tree termination, and a listener
        // can keep its inherited stdout/stderr handles open long enough to
        // deadlock the capture join after Ctrl+C.
        let _ = cmd.status().await;
    }
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        // Process group: negative pid.
        let pg = Pid::from_raw(-(pid as i32));
        if kill(pg, Signal::SIGKILL).is_err() {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
    }
}

#[async_trait]
impl FileSystem for OsExecutionEnv {
    fn native_file_path(&self, path: &str) -> Option<PathBuf> {
        #[cfg(unix)]
        return Some(self.resolve_path(path));
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }

    async fn try_acquire_writer_lease(
        &self,
        path: &str,
    ) -> Result<Option<Box<dyn WriterLease>>, FileError> {
        let session_path = self.resolve_path(path);
        let lock_path = PathBuf::from(format!("{}.lock", session_path.display()));
        let display_path = session_path.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || {
            use fs2::FileExt;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(|error| io_to_file_error(error, Some(&lock_path.to_string_lossy())))?;
            file.try_lock_exclusive().map_err(|error| {
                FileError::new(
                    FileErrorCode::PermissionDenied,
                    format!("writer lease is already held for {display_path}"),
                )
                .with_path(lock_path.to_string_lossy())
                .with_source(Box::new(error))
            })?;
            // A deleter can unlink the lock while a contender holds an open
            // descriptor but has not yet locked it. Only the current inode
            // can grant a lease for this path.
            if !append::open_file_matches_path(&file, &lock_path)
                .map_err(|error| io_to_file_error(error, Some(&lock_path.to_string_lossy())))?
            {
                return Err(FileError::new(
                    FileErrorCode::PermissionDenied,
                    "writer lease file was replaced; reopen the session",
                )
                .with_path(lock_path.to_string_lossy()));
            }
            file.seek(SeekFrom::Start(0))
                .map_err(|error| io_to_file_error(error, Some(&lock_path.to_string_lossy())))?;
            let mut contents = String::new();
            file.read_to_string(&mut contents)
                .map_err(|error| io_to_file_error(error, Some(&lock_path.to_string_lossy())))?;
            let previous = if contents.trim().is_empty() {
                0
            } else {
                contents.trim().parse::<u64>().map_err(|error| {
                    FileError::new(
                        FileErrorCode::Unknown,
                        format!("invalid persisted writer lease fence: {error}"),
                    )
                    .with_path(lock_path.to_string_lossy())
                })?
            };
            let fence = previous.checked_add(1).ok_or_else(|| {
                FileError::new(FileErrorCode::Unknown, "writer lease fence exhausted")
                    .with_path(lock_path.to_string_lossy())
            })?;
            file.seek(SeekFrom::Start(0))
                .and_then(|_| file.set_len(0))
                .and_then(|_| file.write_all(fence.to_string().as_bytes()))
                .and_then(|_| file.sync_all())
                .map_err(|error| io_to_file_error(error, Some(&lock_path.to_string_lossy())))?;
            Ok(Some(
                Box::new(OsWriterLease { file, fence }) as Box<dyn WriterLease>
            ))
        })
        .await
        .map_err(|error| {
            FileError::new(
                FileErrorCode::Unknown,
                format!("writer lease task failed: {error}"),
            )
            .with_path(session_path.to_string_lossy())
        })?
    }

    async fn sync_file(
        &self,
        path: &str,
        data_only: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let error_path = abs.to_string_lossy().into_owned();
        let io_path = error_path.clone();
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&abs)
                .map_err(|error| io_to_file_error(error, Some(&io_path)))?;
            if data_only {
                file.sync_data()
                    .map_err(|error| io_to_file_error(error, Some(&io_path)))
            } else {
                file.sync_all()
                    .map_err(|error| io_to_file_error(error, Some(&io_path)))
            }
        })
        .await
        .map_err(|error| {
            FileError::new(
                FileErrorCode::Unknown,
                format!("file sync task failed: {error}"),
            )
            .with_path(error_path)
        })??;
        Ok(())
    }

    async fn sync_directory(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        #[cfg(unix)]
        {
            let error_path = abs.to_string_lossy().into_owned();
            let io_path = error_path.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::File::open(&abs)
                    .map_err(|error| io_to_file_error(error, Some(&io_path)))?
                    .sync_all()
                    .map_err(|error| io_to_file_error(error, Some(&io_path)))
            })
            .await
            .map_err(|error| {
                FileError::new(
                    FileErrorCode::Unknown,
                    format!("directory sync task failed: {error}"),
                )
                .with_path(error_path)
            })??;
        }
        #[cfg(not(unix))]
        {
            // Windows has no portable directory-handle fsync equivalent in
            // this abstraction. File contents are still synced above, but
            // rename-directory durability remains unproved on this target.
            let _ = abs;
        }
        Ok(())
    }

    async fn sync_file_and_parent(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        #[cfg(unix)]
        {
            let abs = self.resolve_path(path);
            let info = self.file_info(path, cancel).await?;
            if info.kind != FileKind::File {
                return Err(FileError::new(
                    FileErrorCode::NotSupported,
                    "journal synchronization requires a regular file",
                )
                .with_path(path));
            }
            // Use the existing OS implementations, not the compatibility no-op
            // defaults. Both errors propagate; a file-only sync is not success.
            self.sync_file(path, false, cancel).await?;
            let parent = abs.parent().ok_or_else(|| {
                FileError::new(
                    FileErrorCode::NotSupported,
                    "journal has no parent directory",
                )
                .with_path(path)
            })?;
            self.sync_directory(&parent.to_string_lossy(), cancel).await
        }
        #[cfg(not(unix))]
        {
            // The legacy directory sync is a no-op on Windows. Do not promote
            // that compatibility behavior into a physical persistence proof.
            Err(FileError::new(
                FileErrorCode::NotSupported,
                "physical journal synchronization is unsupported on this platform",
            )
            .with_path(path))
        }
    }

    async fn open_append_file(
        &self,
        path: &str,
    ) -> Result<Option<Box<dyn crate::env::AppendFile>>, FileError> {
        let path = self.resolve_path(path);
        Ok(Some(Box::new(append::OsAppendFile::open(path).await?)))
    }

    async fn open_read_file(
        &self,
        path: &str,
    ) -> Result<Option<Arc<dyn crate::env::ReadFile>>, FileError> {
        let path = self.resolve_path(path);
        Ok(Some(Arc::new(read::OsReadFile::open(path).await?)))
    }

    async fn truncate_file(
        &self,
        path: &str,
        len: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let error_path = abs.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new().write(true).open(&abs)?;
            if len > file.metadata()?.len() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "truncation cannot grow a file",
                ));
            }
            file.set_len(len)
        })
        .await
        .map_err(|error| {
            FileError::new(
                FileErrorCode::Unknown,
                format!("file truncation task failed: {error}"),
            )
        })?
        .map_err(|error| io_to_file_error(error, Some(&error_path)))
    }

    fn cwd(&self) -> &Path {
        &self.cwd
    }

    async fn absolute_path(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        check_cancel_file(cancel, Some(path))?;
        Ok(self.resolve_path(path))
    }

    async fn join_path(
        &self,
        parts: &[&str],
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        check_cancel_file(cancel, None)?;
        let mut out = PathBuf::new();
        for p in parts {
            out.push(p);
        }
        Ok(out)
    }

    async fn read_text_file(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let bytes = read_cancellable(&abs, cancel).await?;
        String::from_utf8(bytes).map_err(|e| {
            FileError::new(FileErrorCode::Invalid, format!("invalid utf-8: {e}"))
                .with_path(abs.to_string_lossy())
        })
    }

    async fn read_text_file_bounded(
        &self,
        path: &str,
        max_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<String>, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        read::read_text_file_bounded(&abs, max_bytes, cancel).await
    }

    async fn read_text_lines(
        &self,
        path: &str,
        max_lines: Option<usize>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<String>, FileError> {
        check_cancel_file(cancel, Some(path))?;
        if max_lines.map(|m| m == 0).unwrap_or(false) {
            return Ok(Vec::new());
        }
        let abs = self.resolve_path(path);
        read::read_text_lines(&abs, max_lines, cancel).await
    }

    async fn read_binary_file(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<u8>, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        read_cancellable(&abs, cancel).await
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        // mkdir parent (recursive).
        if let Some(parent) = abs.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = tokio::fs::create_dir_all(parent).await {
                    return Err(io_to_file_error(e, Some(&abs.to_string_lossy())));
                }
            }
        }
        check_cancel_file(cancel, Some(&abs.to_string_lossy()))?;
        write_cancellable(abs, content, cancel).await
    }

    async fn write_new_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let cancel = cancel.cloned();
        // One owned blocking operation retains the opened descriptor even if
        // its async waiter disappears. O_EXCL/create_new is the authority: no
        // separate metadata check, parent mkdir, truncation or cleanup unlink.
        tokio::task::spawn_blocking(move || {
            let display = abs.to_string_lossy();
            check_cancel_file(cancel.as_ref(), Some(&display))?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&abs)
                .map_err(|error| io_to_file_error(error, Some(&display)))?;
            for chunk in content.as_bytes().chunks(64 * 1024) {
                check_cancel_file(cancel.as_ref(), Some(&display))?;
                file.write_all(chunk)
                    .map_err(|error| io_to_file_error(error, Some(&display)))?;
            }
            file.flush()
                .map_err(|error| io_to_file_error(error, Some(&display)))
        })
        .await
        .map_err(|_| {
            FileError::new(
                FileErrorCode::Unknown,
                "exclusive file creation task stopped",
            )
        })?
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        if let Some(parent) = abs.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
        }
        use tokio::io::AsyncWriteExt;
        let res = match tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&abs)
            .await
        {
            Ok(mut f) => {
                // Tokio may acknowledge a buffered write before the blocking
                // filesystem operation completes. Await it before returning so
                // an immediate read/metadata call observes the appended bytes.
                match f.write_all(content.as_bytes()).await {
                    Ok(()) => f.flush().await,
                    Err(error) => Err(error),
                }
            }
            Err(e) => return Err(io_to_file_error(e, Some(&abs.to_string_lossy()))),
        };
        res.map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))
    }

    async fn rename_file(
        &self,
        source: &str,
        dest: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(source))?;
        let src = self.resolve_path(source);
        let dst = self.resolve_path(dest);
        tokio::fs::rename(&src, &dst)
            .await
            .map_err(|e| io_to_file_error(e, Some(&src.to_string_lossy())))
    }

    async fn file_info(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<FileInfo, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let meta = tokio::fs::symlink_metadata(&abs)
            .await
            .map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))?;
        let ft = meta.file_type();
        let kind = if ft.is_file() {
            FileKind::File
        } else if ft.is_dir() {
            FileKind::Directory
        } else if ft.is_symlink() {
            FileKind::Symlink
        } else {
            return Err(
                FileError::new(FileErrorCode::Invalid, "Unsupported file type")
                    .with_path(abs.to_string_lossy()),
            );
        };
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Ok(FileInfo {
            name: abs
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| abs.to_string_lossy().into_owned()),
            path: abs.clone(),
            kind,
            size: meta.len(),
            mtime_ms,
        })
    }

    async fn list_dir(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<FileInfo>, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let mut entries = tokio::fs::read_dir(&abs)
            .await
            .map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))?;
        let mut out = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))?
        {
            if let Some(t) = cancel {
                if t.is_cancelled() {
                    return Err(FileError::aborted().with_path(abs.to_string_lossy()));
                }
            }
            let ep = entry.path();
            let meta = match tokio::fs::symlink_metadata(&ep).await {
                Ok(m) => m,
                Err(e) => {
                    // Skip unsupported types silently; propagate real stat errors.
                    let code = crate::error::io_to_file_code(&e);
                    if code == FileErrorCode::NotSupported {
                        continue;
                    }
                    return Err(io_to_file_error(e, Some(&ep.to_string_lossy())));
                }
            };
            let ft = meta.file_type();
            let kind = if ft.is_file() {
                FileKind::File
            } else if ft.is_dir() {
                FileKind::Directory
            } else if ft.is_symlink() {
                FileKind::Symlink
            } else {
                continue; // silently skip sockets/fifos/etc.
            };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            out.push(FileInfo {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: ep,
                kind,
                size: meta.len(),
                mtime_ms,
            });
        }
        Ok(out)
    }

    async fn has_file_with_suffix(
        &self,
        path: &str,
        suffix: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let error_path = abs.to_string_lossy().into_owned();
        let suffix = String::from(suffix);
        let cancel = cancel.cloned();
        // One blocking job, not one lstat + runtime round-trip per entry. Session
        // existence checks need names/types only, not every sidecar's metadata.
        tokio::task::spawn_blocking(move || {
            check_cancel_file(cancel.as_ref(), Some(&abs.to_string_lossy()))?;
            let entries = std::fs::read_dir(&abs)
                .map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))?;
            for entry in entries {
                check_cancel_file(cancel.as_ref(), Some(&abs.to_string_lossy()))?;
                let entry = entry.map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))?;
                if !entry.file_name().to_string_lossy().ends_with(&suffix) {
                    continue;
                }
                let kind = match entry.file_type() {
                    Ok(kind) => kind,
                    Err(error)
                        if crate::error::io_to_file_code(&error) == FileErrorCode::NotSupported =>
                    {
                        continue
                    }
                    Err(error) => {
                        return Err(io_to_file_error(
                            error,
                            Some(&entry.path().to_string_lossy()),
                        ))
                    }
                };
                check_cancel_file(cancel.as_ref(), Some(&abs.to_string_lossy()))?;
                if kind.is_file() || kind.is_symlink() {
                    return Ok(true);
                }
            }
            check_cancel_file(cancel.as_ref(), Some(&abs.to_string_lossy()))?;
            Ok(false)
        })
        .await
        .map_err(|error| {
            FileError::new(
                FileErrorCode::Unknown,
                format!("directory scan task failed: {error}"),
            )
            .with_path(error_path)
        })?
    }

    async fn canonical_path(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        tokio::fs::canonicalize(&abs)
            .await
            .map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))
    }

    async fn exists(
        &self,
        path: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        match tokio::fs::symlink_metadata(&abs).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_to_file_error(e, Some(&abs.to_string_lossy()))),
        }
    }

    async fn create_dir(
        &self,
        path: &str,
        recursive: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let res = if recursive {
            tokio::fs::create_dir_all(&abs).await
        } else {
            tokio::fs::create_dir(&abs).await
        };
        res.map_err(|e| io_to_file_error(e, Some(&abs.to_string_lossy())))
    }

    async fn remove(
        &self,
        path: &str,
        recursive: bool,
        force: bool,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), FileError> {
        check_cancel_file(cancel, Some(path))?;
        let abs = self.resolve_path(path);
        let res = if recursive {
            tokio::fs::remove_dir_all(&abs).await
        } else {
            // Try file first, then empty dir.
            match tokio::fs::remove_file(&abs).await {
                Ok(()) => Ok(()),
                Err(_) => tokio::fs::remove_dir(&abs).await,
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && force => Ok(()),
            Err(e) => Err(io_to_file_error(e, Some(&abs.to_string_lossy()))),
        }
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        check_cancel_file(cancel, None)?;
        let prefix = prefix.unwrap_or("tmp-");
        // Use tempfile's NamedTempFile-less builder for a dir.
        let tmp =
            tempfile::tempdir_in(std::env::temp_dir()).map_err(|e| io_to_file_error(e, None))?;
        // tempfile picks a random name; rename to include the prefix.
        let path = tmp.path().to_path_buf();
        std::mem::forget(tmp); // keep the dir alive; caller manages cleanup.
                               // Build a prefixed sibling.
        let final_path = std::env::temp_dir().join(format!("{}{}", prefix, random_suffix()));
        // Rename the tempdir into the prefixed path.
        if let Err(e) = tokio::fs::rename(&path, &final_path).await {
            // Fallback: just return the original random path.
            let _ = e;
            return Ok(path);
        }
        Ok(final_path)
    }

    async fn create_temp_file(
        &self,
        prefix: &str,
        suffix: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<PathBuf, FileError> {
        check_cancel_file(cancel, None)?;
        // Create an isolated temp dir (matching the TS pattern of one dir per
        // file), then write an empty file named `<prefix><random><suffix>`.
        let dir = self.create_temp_dir(Some("tmp-"), cancel).await?;
        let name = format!("{}{}{}", prefix, random_suffix(), suffix);
        let path = dir.join(name);
        tokio::fs::File::create(&path)
            .await
            .map_err(|e| io_to_file_error(e, Some(&path.to_string_lossy())))?;
        Ok(path)
    }

    async fn cleanup(&self) {
        let pids: Vec<u32> = self
            .active_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect();
        for pid in pids {
            kill_process_tree(pid).await;
        }
        self.active_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Read a file to bytes, honoring cooperative cancellation.
async fn read_cancellable(
    path: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, FileError> {
    let read = tokio::fs::read(path);
    let res = match cancel {
        Some(t) => tokio::select! {
            r = read => r,
            _ = t.cancelled() => return Err(FileError::aborted().with_path(path.to_string_lossy())),
        },
        None => read.await,
    };
    res.map_err(|e| io_to_file_error(e, Some(&path.to_string_lossy())))
}

/// Observe cancellation immediately before opening the destination. Once
/// truncation can begin, wait for the write and report its actual I/O result.
async fn write_cancellable(
    path: PathBuf,
    content: FileContent,
    cancel: Option<&CancellationToken>,
) -> Result<(), FileError> {
    let task_path = path.clone();
    let cancel = cancel.cloned();
    tokio::task::spawn_blocking(move || {
        let path = task_path.to_string_lossy();
        check_cancel_file(cancel.as_ref(), Some(&path))?;
        let write = || -> std::io::Result<()> {
            let mut file = std::fs::File::create(&task_path)?;
            file.write_all(content.as_bytes())?;
            file.flush()
        };
        write().map_err(|error| io_to_file_error(error, Some(&path)))
    })
    .await
    .map_err(|error| {
        FileError::new(FileErrorCode::Unknown, "file write task failed")
            .with_path(path.to_string_lossy())
            .with_source(Box::new(error))
    })?
}

fn random_suffix() -> String {
    // Short random suffix via uuid v4 (no Time—it's a UUID, not a timestamp).
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Clone, Copy)]
enum Streamed<'a> {
    None,
    Merged(&'a tokio::sync::mpsc::Sender<String>),
    Tagged(&'a tokio::sync::mpsc::Sender<(bool, String)>),
}
impl Streamed<'_> {
    async fn send(self, is_stderr: bool, chunk: String) {
        match self {
            Self::None => {}
            Self::Merged(sender) => {
                let _ = sender.send(chunk).await;
            }
            Self::Tagged(sender) => {
                let _ = sender.send((is_stderr, chunk)).await;
            }
        }
    }
}

async fn drain_shell_pipe(
    pipe: Option<impl tokio::io::AsyncRead + Unpin>,
    mut callback: Option<Box<dyn FnMut(&str) + Send + '_>>,
    retained: &mut String,
    streamed: Streamed<'_>,
    is_stderr: bool,
    shell_exited: &CancellationToken,
    cancel: Option<&CancellationToken>,
) {
    use tokio::io::AsyncReadExt;
    use tokio::time::{Duration, Instant};

    let Some(mut pipe) = pipe else { return };
    let mut buffer = [0u8; 8192];
    let mut decoder = crate::output_decode::StreamDecoder::new();
    let mut drain_budget = Duration::from_millis(EXIT_STDIO_GRACE_MS);
    let cancelled = async {
        match cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancelled);
    loop {
        let read = async {
            let read = pipe.read(&mut buffer);
            tokio::pin!(read);
            tokio::select! {
                biased;
                _ = shell_exited.cancelled() => {},
                result = &mut read => return result.unwrap_or(0),
            }

            // Apply the post-exit budget only to reading the pipe. Time spent
            // delivering a chunk to a slow consumer must not cut off later reads.
            if drain_budget.is_zero() {
                return 0;
            }
            let started = Instant::now();
            // A descendant may hold a pipe open after its parent has exited.
            // Even this final read must work on an I/O-only macOS runtime.
            #[cfg(target_os = "macos")]
            let count = tokio::select! {
                biased;
                result = &mut read => result.unwrap_or(0),
                () = futures_timer::Delay::new(drain_budget) => 0,
            };
            #[cfg(not(target_os = "macos"))]
            let count = tokio::time::timeout(drain_budget, &mut read)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(0);
            drain_budget = drain_budget.saturating_sub(started.elapsed());
            count
        };
        let count = tokio::select! {
            biased;
            _ = &mut cancelled => 0,
            count = read => count,
        };
        let chunk = if count == 0 {
            decoder.finish()
        } else {
            decoder.push(&buffer[..count])
        };
        if !chunk.is_empty() {
            if let Some(callback) = callback.as_mut() {
                callback(&chunk);
            }
            if matches!(streamed, Streamed::None) {
                retained.push_str(&chunk);
            } else {
                streamed.send(is_stderr, chunk).await;
            }
        }
        if count == 0 {
            break;
        }
    }
}

impl OsExecutionEnv {
    /// Execute an absolute, pre-approved program directly. Reuse the normal
    /// process group/job, deadline, cancellation, and bounded pipe transport.
    pub async fn exec_program_streamed(
        &self,
        program: PathBuf,
        args: Vec<String>,
        timeout: std::time::Duration,
        cancel: &CancellationToken,
        output: tokio::sync::mpsc::Sender<(bool, String)>,
    ) -> Result<i32, ExecutionError> {
        if !program.is_absolute() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::SpawnError,
                "expected an absolute program path",
            ));
        }
        let config = ShellConfig {
            shell: program,
            args,
            transport: CommandTransport::Direct,
        };
        let options = ShellExecOptions {
            inherit_env: false,
            cancel: Some(cancel),
            timeout: Some(timeout.as_secs_f64()),
            ..Default::default()
        };
        self.exec_configured(
            "",
            options,
            Streamed::Tagged(&output),
            config,
            Some(timeout),
            self.cwd.clone(),
        )
        .await
        .map(|o| o.exit_code)
    }

    async fn exec_inner(
        &self,
        command: &str,
        options: ShellExecOptions<'_>,
        streamed: Streamed<'_>,
    ) -> Result<ShellOutput, ExecutionError> {
        // Pre-flight abort.
        check_cancel_exec(options.cancel)?;
        // Resolve timeout.
        let timeout = match resolve_timeout(options.timeout) {
            Ok(t) => t,
            Err(e) => return Err(e),
        };
        // Resolve cwd.
        let cwd = match &options.cwd {
            Some(c) => self.resolve_path(&c.to_string_lossy()),
            None => self.cwd.clone(),
        };
        // Shell config. An explicit override is used by native shell tools
        // such as PowerShell; otherwise preserve the default Bash behavior.
        let shell_cfg = match &options.shell {
            Some(override_shell) => ShellConfig {
                shell: override_shell.program.clone(),
                args: override_shell.args.clone(),
                transport: CommandTransport::Argv,
            },
            None => self.get_shell_config().await?,
        };
        self.exec_configured(command, options, streamed, shell_cfg, timeout, cwd)
            .await
    }

    async fn exec_configured(
        &self,
        command: &str,
        options: ShellExecOptions<'_>,
        streamed: Streamed<'_>,
        shell_cfg: ShellConfig,
        timeout: Option<std::time::Duration>,
        cwd: PathBuf,
    ) -> Result<ShellOutput, ExecutionError> {
        // Verify cwd exists.
        if !cwd.exists() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::SpawnError,
                format!(
                    "Working directory does not exist: {}\nCannot execute bash commands.",
                    cwd.display()
                ),
            ));
        }

        check_cancel_exec(options.cancel)?;
        // Build the spawn.
        let mut cmd = tokio::process::Command::new(&shell_cfg.shell);
        cmd.current_dir(&cwd);
        cmd.env_clear();
        // Non-interactive defaults apply even when `inherit_env` is false: a
        // caller asking for a clean environment is not asking for a prompt.
        // They sit before the inherit loop so any explicit value wins.
        for (k, v) in NON_INTERACTIVE_SHELL_ENV {
            cmd.env(k, v);
        }
        // Default Git Bash to UTF-8 while preserving explicit POSIX locale
        // overrides. LC_ALL would mask LANG and the individual LC_* values.
        #[cfg(windows)]
        if options.shell.is_none() {
            cmd.env("LANG", "C.UTF-8");
        }
        // Environment: inherit + shell_env + per-call. The host's own private
        // plumbing (`HOST_PRIVATE_ENV`) is skipped: it describes *this* process,
        // not the shell or anything the shell runs, and inheriting it makes a
        // nested `rpi` misreport its session. A caller that genuinely wants a
        // value passed down can still set it explicitly through `env`/`shell_env`
        // below (those are applied after this loop and win).
        if options.inherit_env {
            let mut inherit = |name: &str, value: &str| {
                if !is_host_private_env(name) {
                    cmd.env(name, value);
                }
            };
            match &self.environment {
                Some(environment) => {
                    for (name, value) in environment {
                        inherit(name, value);
                    }
                }
                None => {
                    for (name, value) in std::env::vars() {
                        inherit(&name, &value);
                    }
                }
            }
        }
        if let Some(base) = self
            .shell_env
            .as_ref()
            .filter(|_| !matches!(shell_cfg.transport, CommandTransport::Direct))
        {
            for (k, v) in base {
                cmd.env(k, v);
            }
        }
        if let Some(extra) = &options.env {
            for (k, v) in extra {
                cmd.env(k, v);
            }
        }
        // stdio.
        cmd.kill_on_drop(true);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            cmd.process_group(0); // child becomes its own group leader.
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
            // Suspended until it is in its job (see `shell_jobs::start`).
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }

        cmd.args(&shell_cfg.args);
        match shell_cfg.transport {
            CommandTransport::Direct => {
                cmd.stdin(std::process::Stdio::null());
            }
            CommandTransport::Argv => {
                // Commands given as arguments have no input. Provide EOF from
                // spawn, even while another thread is launching a process.
                cmd.stdin(std::process::Stdio::null());
                cmd.arg(command);
            }
            CommandTransport::Stdin => {
                // Legacy WSL bash reads the script from stdin via `bash -s`.
                cmd.stdin(std::process::Stdio::piped());
            }
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Err(ExecutionError::new(
                    ExecutionErrorCode::SpawnError,
                    format!("failed to spawn shell: {e}"),
                ));
            }
        };
        let pid = child.id();
        let mut process_guard = ShellProcessGuard {
            pid,
            active: self.active_pids.clone(),
        };
        #[cfg(windows)]
        {
            let started = match (pid, child.raw_handle()) {
                (Some(pid), Some(process)) => shell_jobs::start(pid, process),
                _ => Err("the shell has no process handle".to_owned()),
            };
            if let Err(error) = started {
                if let Some(pid) = pid {
                    shell_jobs::forget(pid);
                }
                let _ = child.start_kill();
                return Err(ExecutionError::new(
                    ExecutionErrorCode::SpawnError,
                    format!("failed to start shell: {error}"),
                ));
            }
        }
        if let Some(pid) = pid {
            self.active_pids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pid);
        }

        let stdin = child.stdin.take();
        let stop_input = CancellationToken::new();
        let deadline = timeout.map(|duration| tokio::time::Instant::now() + duration);
        let mut stdout_buf = String::new();
        let mut stderr_buf = String::new();
        let cancel = options.cancel;
        let shell_exited = CancellationToken::new();
        let stdout_task = drain_shell_pipe(
            child.stdout.take(),
            options.on_stdout,
            &mut stdout_buf,
            streamed,
            false,
            &shell_exited,
            cancel,
        );
        let stderr_task = drain_shell_pipe(
            child.stderr.take(),
            options.on_stderr,
            &mut stderr_buf,
            streamed,
            true,
            &shell_exited,
            cancel,
        );

        // Drive script input, both output pipes, and process termination
        // together. A shell can fill an output pipe before reading more stdin.
        let mut timed_out = false;
        let exit_status = {
            let status_fut = async {
                let expired = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let cancelled = async {
                    match cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    status = wait_for_child(&mut child) => return status,
                    () = expired => timed_out = true,
                    () = cancelled => {}
                }
                stop_input.cancel();
                if let Some(pid) = child.id() {
                    kill_process_tree(pid).await;
                }
                wait_for_child(&mut child).await
            };
            tokio::pin!(status_fut, stdout_task, stderr_task);
            let (mut stdout_done, mut stderr_done) = (false, false);
            let status_res = {
                let stdin_task = async {
                    let Some(mut stdin) = stdin else { return };
                    use tokio::io::AsyncWriteExt;

                    // Dropping the pipe signals EOF to bash -s. A shell that
                    // exits early can close it first and still report its own
                    // exit status.
                    tokio::select! {
                        biased;
                        () = stop_input.cancelled() => {}
                        () = async {
                            if stdin.write_all(command.as_bytes()).await.is_ok() {
                                let _ = stdin.flush().await;
                            }
                        } => {}
                    }
                };
                tokio::pin!(stdin_task);
                let mut stdin_done = false;
                loop {
                    tokio::select! {
                        status = &mut status_fut => break status,
                        () = &mut stdin_task, if !stdin_done => stdin_done = true,
                        () = &mut stdout_task, if !stdout_done => stdout_done = true,
                        () = &mut stderr_task, if !stderr_done => stderr_done = true,
                    }
                }
            };
            // Disarm immediately after a successful wait, before any await:
            // the shell has been reaped and its PID may now be reused.
            if status_res.is_ok() {
                process_guard.finish();
            }
            // Each reader now limits time spent on its pipe so an inherited
            // pipe can't hold the call open. Join both readers through delivery.
            shell_exited.cancel();
            tokio::join!(
                async {
                    if !stdout_done {
                        (&mut stdout_task).await;
                    }
                },
                async {
                    if !stderr_done {
                        (&mut stderr_task).await;
                    }
                },
            );
            status_res
        };

        // Give trailing stdio a brief grace period. Only the timed-out and
        // cancelled paths still owe a wait: on the normal path the drain above
        // already capped it.
        if timed_out {
            let _ = tokio::time::sleep(std::time::Duration::from_millis(EXIT_STDIO_GRACE_MS)).await;
        }

        // Resolution priority: timedOut → cancelled → status.
        let status = match exit_status {
            Ok(s) => s,
            Err(e) => {
                return Err(ExecutionError::new(
                    ExecutionErrorCode::SpawnError,
                    format!("child wait failed: {e}"),
                ));
            }
        };
        if timed_out {
            return Err(ExecutionError::timeout(
                options.timeout.map(|f| f as u64).unwrap_or(0),
            ));
        }
        if cancel.map(|t| t.is_cancelled()).unwrap_or(false) {
            return Err(ExecutionError::aborted());
        }
        let exit_code = status.code().unwrap_or({
            if matches!(shell_cfg.transport, CommandTransport::Direct) {
                -1
            } else {
                0
            }
        });
        Ok(ShellOutput {
            stdout: stdout_buf,
            stderr: stderr_buf,
            exit_code,
        })
    }
}

#[async_trait]
impl Shell for OsExecutionEnv {
    async fn exec<'a>(
        &'a self,
        command: &str,
        options: ShellExecOptions<'a>,
    ) -> Result<ShellOutput, ExecutionError> {
        self.exec_inner(command, options, Streamed::None).await
    }

    async fn exec_streamed<'a>(
        &'a self,
        command: &str,
        options: ShellExecOptions<'a>,
        output: tokio::sync::mpsc::Sender<String>,
    ) -> Result<i32, ExecutionError> {
        self.exec_inner(command, options, Streamed::Merged(&output))
            .await
            .map(|result| result.exit_code)
    }

    async fn exec_streamed_tagged<'a>(
        &'a self,
        command: &str,
        options: ShellExecOptions<'a>,
        output: tokio::sync::mpsc::Sender<(bool, String)>,
    ) -> Result<i32, ExecutionError> {
        self.exec_inner(command, options, Streamed::Tagged(&output))
            .await
            .map(|result| result.exit_code)
    }

    async fn cleanup(&self) {
        FileSystem::cleanup(self).await
    }
}

#[async_trait]
impl ExecutionEnv for OsExecutionEnv {}

#[async_trait]
impl MutatingEnv for OsExecutionEnv {
    fn as_env(&self) -> &dyn ExecutionEnv {
        self
    }
    fn mutation_registry(&self) -> &MutationQueueRegistry {
        &self.registry
    }
}

#[cfg(test)]
mod stdin_transport_tests {
    use super::*;
    use std::time::Duration;

    /// The script body must exceed the OS pipe buffer (64 KiB on Linux and
    /// Windows) so a shell that stops reading stdin blocks the writer. ~264 KiB
    /// is four times that; the 2 MiB this replaced made the upload itself take
    /// ~3.4 s on Windows (measured ~630 KiB/s through a Cygwin pipe), longer
    /// than the deadline the test used to assert against.
    fn long_script(first: &str, last: &str) -> String {
        format!(
            "{first}\n{}{last}\n",
            "# benign stdin pipe fixture data\n".repeat(8 * 1024)
        )
    }

    async fn exec_stdin(
        env: &OsExecutionEnv,
        script: &str,
        options: ShellExecOptions<'_>,
    ) -> Result<ShellOutput, ExecutionError> {
        let config = ShellConfig {
            shell: env.get_shell_config().await?.shell,
            args: vec!["-s".to_owned()],
            transport: CommandTransport::Stdin,
        };
        let timeout = resolve_timeout(options.timeout)?;
        env.exec_configured(
            script,
            options,
            Streamed::None,
            config,
            timeout,
            env.cwd.clone(),
        )
        .await
    }

    #[test]
    fn the_fixture_exceeds_the_stdin_pipe_buffer() {
        // The peer tests need a writer that cannot finish before the shell
        // reads stdin; keep the script body above the 64 KiB pipe buffer even
        // if the fixture is trimmed again.
        assert!(long_script("", "").len() > 64 * 1024);
    }

    #[tokio::test]
    async fn stdin_transport_drains_output_while_sending_the_script() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        let script = long_script(
            "head -c 262144 /dev/zero | tr '\\0' a; head -c 262144 /dev/zero | tr '\\0' b >&2",
            "printf 'end of script'",
        );
        // The outer deadline is the deadlock guard. Do not give the shell its
        // own 3 s deadline: upload time is machine-dependent, and this test
        // asserts that output drains while stdin is still being written, not a
        // throughput bound.
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            exec_stdin(&env, &script, ShellExecOptions::default()),
        )
        .await
        .expect("shell blocked feeding stdin while its output pipes were full");
        let output = match output {
            Err(error) if error.code == ExecutionErrorCode::ShellUnavailable => return,
            output => output.unwrap(),
        };
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout.len(), 262144 + "end of script".len());
        assert!(output.stdout.ends_with("end of script"));
        assert_eq!(output.stderr.len(), 262144);
        assert!(output.stderr.bytes().all(|byte| byte == b'b'));
    }

    #[tokio::test]
    async fn stdin_transport_timeout_covers_blocked_script_upload() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        let script = long_script("sleep 30", "printf 'unexpected completion'");
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            exec_stdin(
                &env,
                &script,
                ShellExecOptions {
                    timeout: Some(0.15),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("command timeout did not start while stdin was blocked")
        .unwrap_err();
        if error.code == ExecutionErrorCode::ShellUnavailable {
            return;
        }
        assert_eq!(error.code, ExecutionErrorCode::Timeout);
    }

    #[tokio::test]
    async fn stdin_transport_cancellation_covers_blocked_script_upload() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        let script = long_script("sleep 30", "printf 'unexpected completion'");
        let signal = CancellationToken::new();
        let (result, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(3),
                exec_stdin(
                    &env,
                    &script,
                    ShellExecOptions {
                        cancel: Some(&signal),
                        ..Default::default()
                    },
                ),
            ),
            async {
                tokio::time::sleep(Duration::from_millis(150)).await;
                signal.cancel();
            },
        );
        let error = result
            .expect("cancellation was not observed while stdin was blocked")
            .unwrap_err();
        if error.code == ExecutionErrorCode::ShellUnavailable {
            return;
        }
        assert_eq!(error.code, ExecutionErrorCode::Aborted);
    }

    #[tokio::test]
    async fn stdin_transport_keeps_a_deliberate_early_exit_code() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        let script = long_script(
            "printf 'early exit'; exit 7",
            "printf 'unexpected completion'",
        );
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            exec_stdin(&env, &script, ShellExecOptions::default()),
        )
        .await
        .expect("shell blocked after closing its stdin");
        let output = match result {
            Err(error) if error.code == ExecutionErrorCode::ShellUnavailable => return,
            output => output.unwrap(),
        };
        assert_eq!(output.exit_code, 7);
        assert_eq!(output.stdout, "early exit");
    }
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    #[test]
    fn queued_overwrite_cancelled_before_open_preserves_existing_bytes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("note.txt");
            std::fs::write(&path, b"original").unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            entered_rx.await.unwrap();

            let signal = CancellationToken::new();
            let write = write_cancellable(
                path.clone(),
                FileContent::Text("replacement".into()),
                Some(&signal),
            );
            tokio::pin!(write);
            let queued = futures::poll!(&mut write).is_pending();
            signal.cancel();
            release_tx.send(()).unwrap();
            blocker.await.unwrap();

            assert!(queued, "overwrite should be queued on the blocking pool");
            let result = write.await;
            let contents = std::fs::read(&path).unwrap();
            assert_eq!(
                contents, b"original",
                "queued cancellation changed the file (write result: {result:?})"
            );
            assert_eq!(result.unwrap_err().code, FileErrorCode::Aborted);
        });
    }

    #[tokio::test]
    async fn os_backend_syncs_staged_file_and_publication_directory() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        env.write_file("staged", FileContent::Text("durable slice".into()), None)
            .await
            .unwrap();
        env.sync_file("staged", false, None).await.unwrap();
        env.sync_directory(".", None).await.unwrap();
    }

    #[tokio::test]
    async fn os_writer_lease_persists_and_verifies_a_monotonic_fence() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        let first = env
            .try_acquire_writer_lease("journal.jsonl")
            .await
            .unwrap()
            .unwrap();
        first.verify_fence().unwrap();
        drop(first);
        let second = env
            .try_acquire_writer_lease("journal.jsonl")
            .await
            .unwrap()
            .unwrap();
        second.verify_fence().unwrap();
        drop(second);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("journal.jsonl.lock")).unwrap(),
            "2"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn os_writer_lease_releases_a_shared_open_file_description() {
        let temp = tempfile::tempdir().unwrap();
        let env = OsExecutionEnv::with_cwd(temp.path().to_path_buf());
        let lock = temp.path().join("journal.jsonl.lock");
        std::fs::write(&lock, "1").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&file).unwrap();
        let inherited = file.try_clone().unwrap();
        let lease = OsWriterLease { file, fence: 1 };
        assert!(env.try_acquire_writer_lease("journal.jsonl").await.is_err());
        drop(lease);
        let next = env
            .try_acquire_writer_lease("journal.jsonl")
            .await
            .expect("retired writer retained a lock through the shared description")
            .unwrap();
        next.verify_fence().unwrap();
        assert_eq!(std::fs::read_to_string(lock).unwrap(), "2");
        drop(inherited);
    }
}

/// Shell discovery on Windows. The bug these guard: on a machine with Git for
/// Windows installed outside `%ProgramFiles%` (e.g. `D:\Git`), the old probe
/// missed it and fell through to `where bash.exe`, whose first hit is the WSL
/// launcher in `System32` — a stub that exits 1 writing UTF-16LE.
#[cfg(all(test, windows))]
mod windows_shell_tests {
    use super::*;
    use std::sync::Mutex;

    /// `RPI_BASH_PATH` is process-global, so these tests must not overlap.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Clears `RPI_BASH_PATH` even if an assertion panics.
    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(BASH_PATH_ENV);
        }
    }

    #[test]
    fn wsl_launcher_is_recognised_on_any_drive_and_separator() {
        for path in [
            r"C:\Windows\System32\bash.exe",
            r"c:\windows\system32\BASH.EXE",
            "C:/Windows/System32/bash.exe",
            r"D:\Windows\Sysnative\bash.exe",
        ] {
            assert!(is_legacy_wsl_bash_path(Path::new(path)), "{path}");
        }
        for path in [
            r"D:\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\msys64\usr\bin\bash.exe",
            r"C:\Windows\System32\notbash.exe",
        ] {
            assert!(!is_legacy_wsl_bash_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn git_exe_maps_to_its_install_root() {
        for (exe, root) in [
            (r"D:\Git\cmd\git.exe", r"D:\Git"),
            (r"D:\Git\bin\git.exe", r"D:\Git"),
            (r"D:\Git\mingw64\bin\git.exe", r"D:\Git"),
            (r"D:\Git\mingw32\bin\git.exe", r"D:\Git"),
        ] {
            assert_eq!(
                git_install_root(Path::new(exe)),
                Some(PathBuf::from(root)),
                "{exe}"
            );
        }
        // Not a Git for Windows layout: do not invent a root.
        assert_eq!(git_install_root(Path::new(r"D:\tools\git.exe")), None);
    }

    #[test]
    fn wsl_launcher_is_refused_before_it_reaches_the_spawn() {
        let error = validate_bash_path(
            Path::new(r"C:\Windows\System32\bash.exe"),
            "Configured shellPath",
        )
        .expect_err("WSL is not a supported shell");
        assert_eq!(error.code, ExecutionErrorCode::ShellUnavailable);
        assert!(error.to_string().contains("WSL"), "{error}");
        assert!(error.to_string().contains(BASH_PATH_ENV), "{error}");
    }

    #[tokio::test]
    async fn explicit_bash_path_env_wins_over_discovery() {
        let _lock = lock_env();
        let _guard = EnvGuard;
        let temp = tempfile::tempdir().unwrap();
        let fake = temp.path().join("bash.exe");
        std::fs::write(&fake, b"").unwrap();
        std::env::set_var(BASH_PATH_ENV, &fake);

        let config = windows_probe_bash().await.expect("explicit bash path");
        assert_eq!(config.shell, fake);
        assert_eq!(config.args, vec!["-c".to_string()]);
    }

    #[tokio::test]
    async fn missing_explicit_bash_path_fails_loudly() {
        let _lock = lock_env();
        let _guard = EnvGuard;
        let missing = std::env::temp_dir().join("rpi-no-such-bash.exe");
        std::env::set_var(BASH_PATH_ENV, &missing);

        let error = windows_probe_bash()
            .await
            .expect_err("a broken override must not fall back");
        assert_eq!(error.code, ExecutionErrorCode::ShellUnavailable);
        assert!(error.to_string().contains(BASH_PATH_ENV), "{error}");
        assert!(error.to_string().contains("not found"), "{error}");
    }

    #[tokio::test]
    async fn wsl_explicit_bash_path_fails_loudly() {
        let _lock = lock_env();
        let _guard = EnvGuard;
        std::env::set_var(BASH_PATH_ENV, r"C:\Windows\System32\bash.exe");

        let error = windows_probe_bash()
            .await
            .expect_err("WSL must not be accepted as the shell");
        assert_eq!(error.code, ExecutionErrorCode::ShellUnavailable);
        assert!(error.to_string().contains("WSL"), "{error}");
    }
}

/// Validate a timeout (seconds). Mirrors `resolveTimeoutMs` semantics.
fn resolve_timeout(timeout: Option<f64>) -> Result<Option<std::time::Duration>, ExecutionError> {
    match timeout {
        None => Ok(None),
        Some(secs) => {
            if !secs.is_finite() || secs <= 0.0 {
                return Err(ExecutionError::new(
                    ExecutionErrorCode::Timeout,
                    "Invalid timeout: must be a finite number of seconds",
                ));
            }
            let ms = secs * 1000.0;
            if ms > MAX_TIMEOUT_MS as f64 {
                return Err(ExecutionError::new(
                    ExecutionErrorCode::Timeout,
                    format!(
                        "Invalid timeout: maximum is {} seconds",
                        MAX_TIMEOUT_SECONDS
                    ),
                ));
            }
            Ok(Some(std::time::Duration::from_secs_f64(secs)))
        }
    }
}
