//! CLI entry orchestrator. The `main(args)` function that:
//!
//! 1. Parses argv ([`crate::args::parse_args`]).
//! 2. Handles `--help`/`--version` + parse errors + startup warnings.
//! 3. Reads piped stdin (non-TTY ⇒ treat as the initial prompt text).
//! 4. Expands `@file` attachments into an initial-message text block
//!    ([`build_initial_message`]).
//! 5. Resolves the provider + model + thinking level ([`crate::provider::resolve`]).
//! 6. Builds the harness ([`crate::session::build`]).
//! 7. Resolves the effective run mode ([`crate::args::resolve_mode`]) and
//!    dispatches to [`crate::modes`] (`print`/`json`/`interactive`), mapping the
//!    outcome to an exit code.
//!
//! `@file` expansion covers text files; images are detected but not attached to
//! the prompt — the harness `prompt_text` accepts images, but this path does not
//! yet wire an image processor. Binary/non-UTF-8 files error.
//!
use std::io::{IsTerminal, Read};
use std::path::Path;

use rpi_ai::types::{ImageContent, ImageContentType};

use crate::args::{parse_args, print_help, print_version, resolve_mode, Args, RunMode};
use crate::provider::{resolve_with_extensions, ResolveError};
use crate::session::{build_prepared, prepare_cli_extensions, prepare_extensions, BuildError};
use crate::startup_diagnostics::{Phase, StartupSpan};

/// The exit code for a usage/parse error. (TS `main.ts` uses `process.exit(1)`
/// for most error paths; v1 distinguishes usage errors with the conventional
/// `2` so scripts can tell "bad invocation" from "run failed".)
pub const EXIT_USAGE: i32 = 2;
/// The exit code for a runtime failure (model-resolution, harness-build, or
/// run failure). Mirrors TS `process.exitCode` set from `runPrintMode`.
pub const EXIT_RUNTIME: i32 = 1;
/// The exit code when an extension **vetoes** startup at a lifecycle event
/// (e.g. a `BeforeTuiStart` handler returns [`rpi_plugin_sdk::EVENT_HANDLER_ABORT`]).
/// Distinct from [`EXIT_RUNTIME`] so scripts can tell "an extension refused to
/// start" from "the run itself failed".
pub const EXIT_VETOED: i32 = 3;

/// Read a long-flag value from argv, supporting both `--flag <value>` and
/// `--flag=value`, without disturbing the normal parser. Used for the early
/// `--connect` interception.
fn take_flag_value(argv: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg.strip_prefix(&prefix) {
            return Some(value.to_string());
        }
        if arg == flag {
            return iter.next().cloned();
        }
    }
    None
}

/// Resolve the `--connect` auth token: the `--token` flag wins, then the
/// `RPI_SERVER_TOKEN` environment variable (ignoring empty/whitespace values).
fn resolve_connect_token(argv: &[String]) -> Option<String> {
    take_flag_value(argv, "--token").or_else(|| {
        std::env::var("RPI_SERVER_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

// A stdio owner must reach SessionShutdown on a normal process termination,
// not just when it finishes its protocol or gets Ctrl+C.
fn stdio_termination_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, Signal, SignalKind};

        async fn recv(stream: Option<Signal>) {
            if let Some(mut stream) = stream {
                if stream.recv().await.is_some() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }

        // Install both handlers before entering the wait. A failed registration
        // must not suppress an otherwise working handler.
        let term = signal(SignalKind::terminate()).ok();
        let hup = signal(SignalKind::hangup()).ok();
        async move {
            tokio::select! {
                _ = recv(term) => {},
                _ = recv(hup) => {},
            }
        }
    }
    #[cfg(not(unix))]
    std::future::pending()
}

/// The v1 CLI entry point. Mirrors TS `export async function main(args)`.
///
/// Returns the process exit code (0 = success). The binary wrapper
/// ([`crate::bin`] / `src/bin/rpi.rs`) calls this under a tokio runtime and
/// `std::process::exit`s with the returned code.
pub async fn run() -> i32 {
    // Startup profiling wrapper: RPI_TIMING=1 records namespace timings and
    // flushes them to stderr once the run completes, regardless of exit path.
    crate::timings::reset(crate::timings::TimingNamespace::Main);
    let code = run_inner().await;
    crate::timings::print_timings();
    code
}

async fn run_inner() -> i32 {
    let startup = StartupSpan::start(Phase::StartupToHarness);
    // argv[0] is the program name; skip it (TS `main(args)` receives the same,
    // already sliced by the Node CLI entry).
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    // Shared Host control is an explicit independent entry point: never hydrate
    // ambient durable/session/provider/extension state or interpret it as a prompt.
    if argv.first().map(String::as_str) == Some("host") {
        return crate::host::cli::run(&argv[1..]).await;
    }
    if let Some(first) = argv.first_mut() {
        if first == "--native-host" || first.starts_with("--native-host=") {
            *first = first.replacen("--native-host", "--host", 1);
            return crate::host::area_entry::run(&argv).await;
        }
    }
    if matches!(argv.as_slice(), [host, restore] if host == "--host" && restore == "--restore-areas")
    {
        return crate::host::area_entry::run(&argv).await;
    }
    if argv
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--session-preview" || arg.starts_with("--session-preview="))
    {
        return crate::session_preview::run(&argv);
    }
    if let Err(error) = crate::native_durable::experimental_epoch::early_check(&argv) {
        eprintln!("error: {error}");
        return EXIT_USAGE;
    }
    // Safe old-host negotiation: callers discover this flag through --help
    // first. Never fall through to prompts, remote clients, resource commands,
    // trust, migration, leases, credentials, providers or DLL startup.
    if argv
        .iter()
        .any(|a| a == "--resource-capabilities" || a.starts_with("--resource-capabilities="))
    {
        if argv.len() != 1 || argv[0] != "--resource-capabilities" {
            println!(
                "{}",
                serde_json::json!({"version":1,"success":false,"error":"--resource-capabilities must be used alone"})
            );
            return EXIT_USAGE;
        }
        match serde_json::to_string(&crate::resource_selection::capabilities()) {
            Ok(profile) if profile.len() < crate::resource_selection::MAX_CAPABILITIES_BYTES => {
                println!("{profile}");
                return 0;
            }
            _ => {
                println!(
                    "{}",
                    serde_json::json!({"version":1,"success":false,"error":"capability profile exceeds bound"})
                );
                return EXIT_RUNTIME;
            }
        }
    }

    if argv
        .iter()
        .any(|arg| arg == "--resource-session-read" || arg.starts_with("--resource-session-read="))
    {
        return crate::saved_session_read::run(&argv).await;
    }

    if argv.first().map(String::as_str) == Some("__rpi_dev_cleanup") {
        return crate::dev_extension::run_cleanup_helper(&argv[1..]);
    }

    #[cfg(unix)]
    if argv
        .first()
        .is_some_and(|arg| arg == crate::local_host::DAEMON_COMMAND)
    {
        return crate::local_host::run_daemon_command(&argv[1..]).await;
    }

    // Opt-in transparent shared-Host proxy for `rpi --mode rpc` launchers.
    #[cfg(unix)]
    if std::env::var_os("RPI_RPC_SHARED_HOST").as_deref() == Some(std::ffi::OsStr::new("1")) {
        let parsed = crate::args::parse_args(&argv);
        if parsed.mode == crate::args::Mode::Rpc
            && parsed.host.is_none()
            && !parsed.print
            && parsed.errors.is_empty()
        {
            let unsupported = parsed.native_tui
                || parsed.continue_session
                || parsed.resume
                || parsed.no_session
                || parsed.name.is_some()
                || parsed.thinking.is_some()
                || parsed.system_prompt.is_some()
                || !parsed.append_system_prompt.is_empty()
                || !parsed.extension.is_empty()
                || !parsed.skill.is_empty()
                || !parsed.prompt_template.is_empty()
                || parsed.tools.is_some()
                || parsed.exclude_tools.is_some()
                || parsed.no_tools
                || parsed.no_extensions
                || parsed.no_skills
                || parsed.no_builtin_tools
                || parsed.no_context_files
                || parsed.no_prompt_templates
                || parsed.offline
                || parsed.api_key.is_some()
                || parsed.base_url.is_some();
            if !unsupported {
                return crate::local_host::run_rpc_proxy(parsed).await;
            }
        }
    }

    // ---- `rpi --connect <addr>` — pure remote client ----
    // Intercepted before any provider / harness / session / extension work so
    // the client holds no local agent resources at all: it only connects to a
    // running `rpi --server` and renders the remote transcript.
    if let Some(addr) = take_flag_value(&argv, "--connect") {
        if argv
            .iter()
            .any(|arg| arg == "--console" || arg.starts_with("--console="))
        {
            eprintln!("error: --console cannot be combined with --connect");
            return EXIT_USAGE;
        }
        if argv
            .iter()
            .any(|arg| arg == "--host" || arg.starts_with("--host="))
        {
            eprintln!("error: --host cannot be combined with --connect");
            return EXIT_USAGE;
        }
        if argv
            .iter()
            .any(|arg| arg == "--mini" || arg.starts_with("--mini="))
        {
            eprintln!("error: --mini cannot be combined with --connect");
            return EXIT_USAGE;
        }
        let token = resolve_connect_token(&argv);
        return crate::remote::tui::run(&addr, token.as_deref()).await;
    }

    // Normalize the CLI flag into RPI_OFFLINE so early-dispatch subcommands and
    // the regular parsed path all observe the same process-wide gate.
    crate::args::normalize_offline_mode(&argv);

    #[cfg(target_os = "macos")]
    if (argv.is_empty() || argv == ["--native-tui"])
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
    {
        if let Some(code) = crate::host::area_entry::run_default_terminal(argv.is_empty()).await {
            return code;
        }
    }

    // `rpi dev` wraps the normal CLI: consume only development-specific
    // options, then pass every remaining argument through the regular parser.
    let dev_command = argv.first().map(String::as_str);
    let dev_options = if matches!(dev_command, Some("dev" | "dev-local")) {
        match crate::dev_extension::parse_args(&argv[1..]) {
            Ok(options) if options.help => {
                crate::dev_extension::print_help();
                return 0;
            }
            Ok(mut options) => {
                if dev_command == Some("dev-local") {
                    options.local_only = true;
                }
                argv = options.passthrough.clone();
                Some(options)
            }
            Err(error) => {
                eprintln!("error: {error}");
                crate::dev_extension::print_help();
                return EXIT_USAGE;
            }
        }
    } else {
        None
    };

    // ---- Top-level subcommand dispatch (before flag parsing) ----
    // These are top-level subcommands (mirrors TS `runAuthCommand` / the
    // `handlePackageCommand` / `handleConfigCommand` routing in `main.ts`);
    // dispatching them here avoids them being misparsed as prompts. The set is
    // fixed and each handler has a different shape (sync vs async, extra argv
    // inspection), so a `match` on the first argument — not a trait registry —
    // is the right level of abstraction (and matches the `match mode { .. }`
    // dispatch at the end of this function).
    match argv.first().map(String::as_str) {
        Some("auth") => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
            let args = crate::args::parse_args(&argv[1..]);
            if !args.errors.is_empty() {
                for error in &args.errors {
                    eprintln!("error: {error}");
                }
                return EXIT_USAGE;
            }
            let trusted = crate::session::resolve_project_trust(&args, &cwd);
            let _resource_leases = match crate::resource_management::host_leases(&cwd) {
                Ok(leases) => leases,
                Err(error) => {
                    eprintln!("error: {error}");
                    return EXIT_RUNTIME;
                }
            };
            let extension_session = crate::session::load_extensions(
                &crate::config::AgentHome::process(),
                &args,
                &cwd,
                trusted,
                None,
            );
            return crate::auth::run_with_extensions(&argv[1..], extension_session.snapshot_arc())
                .await;
        }
        Some("trust") => return set_workspace_trust(&argv[1..]),
        Some("events") => return crate::events::run(&argv[1..]).await,
        Some("session") => return crate::session_gc::run(&argv[1..]).await,
        Some("update") => return crate::updates::run_self_update(&argv[1..]),
        Some("updates") => return crate::updates::run_updates(&argv[1..]).await,
        Some("install") => return crate::install::run_async(&argv[1..]).await,
        Some("import") => return crate::resource_management::run_import(&argv[1..]),
        Some("uninstall") => return crate::install::uninstall(&argv[1..]),
        Some("extension") => return crate::packages::run_extension(&argv[1..]),
        Some("resource") => return crate::resource_management::run_legacy(&argv[1..]),
        Some("skill" | "skills") => return crate::resource_management::run_skill(&argv[1..]).await,
        Some("package") => return crate::packages::run(&argv[1..]).await,
        // These historical aliases are intentionally rejected instead of
        // falling through to the prompt path.
        Some(removed @ ("pi-package" | "pi-update" | "install-pi" | "uninstall-pi")) => {
            eprintln!(
                "error: `rpi {removed}` is not available; use `rpi package`, `rpi install`, or `rpi update`."
            );
            return EXIT_USAGE;
        }
        // // Never a working invocation; the same fall-through applies.
        // Some("self-update") => {
        //     eprintln!("error: unknown command `self-update`; use `rpi update`");
        //     return EXIT_USAGE;
        // }
        _ => {}
    }

    let package_name = if argv.first().is_some_and(|arg| arg == "run")
        && argv.get(1).is_some_and(|arg| arg == "package")
    {
        match argv.get(2).map(String::as_str) {
            None | Some("--help" | "-h") => {
                println!("rpi run package NAME [rpi options] (native JSONL RPC)");
                return if argv.len() < 3 { EXIT_USAGE } else { 0 };
            }
            Some(name) => Some(name.to_owned()),
        }
    } else {
        None
    };
    let mut parsed = if package_name.is_some() {
        crate::args::parse_startup_args(&argv[3..], true)
    } else {
        parse_args(&argv)
    };
    crate::timings::time("args parsed", crate::timings::TimingNamespace::Main);

    // ---- Parsed startup stages ----
    if let Some(code) = handle_parse_short_circuits(&parsed) {
        return code;
    }

    if parsed.rpc_startup_credential {
        if parsed.mode != crate::args::Mode::Rpc
            || parsed.host.is_some()
            || parsed.api_key.is_some()
        {
            eprintln!("private credential handoff requires owned stdio RPC");
            return EXIT_USAGE;
        }
        use std::io::{Read, Write};
        let mut stdout = std::io::stdout().lock();
        if writeln!(
            stdout,
            "{{\"type\":\"startup_credential_request\",\"protocol\":\"rpi\",\"version\":1}}"
        )
        .and_then(|_| stdout.flush())
        .is_err()
        {
            return EXIT_USAGE;
        }
        drop(stdout);
        let read = || -> Option<String> {
            let mut stdin = std::io::stdin().lock();
            let mut length = [0u8; 4];
            stdin.read_exact(&mut length).ok()?;
            let length = u32::from_be_bytes(length) as usize;
            if !(1..=65536).contains(&length) {
                return None;
            }
            let mut bytes = vec![0; length];
            stdin.read_exact(&mut bytes).ok()?;
            String::from_utf8(bytes).ok()
        };
        let Some(secret) = read() else {
            eprintln!("invalid RPC startup credential");
            return EXIT_USAGE;
        };
        parsed.api_key = Some(secret);
    }

    if parsed.host.is_some() {
        if package_name.is_some() {
            eprintln!("error: --host cannot be combined with `rpi run package`");
            return EXIT_USAGE;
        }
        if dev_options.is_some() {
            eprintln!("error: --host cannot be combined with dev/dev-local");
            return EXIT_USAGE;
        }
        #[cfg(unix)]
        {
            return crate::local_host::run(parsed).await;
        }
        #[cfg(not(unix))]
        {
            eprintln!("error: --host requires Unix-domain sockets");
            return EXIT_USAGE;
        }
    }

    if dev_options.is_some()
        && (parsed.resource_config.is_some() || parsed.resource_transition.is_some())
    {
        eprintln!(
            "error: --resource-config is restart-only and cannot be combined with dev/dev-local"
        );
        return EXIT_USAGE;
    }
    let cwd = match resolve_cwd() {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    let _package_launch = if let Some(name) = package_name {
        if parsed.resource_config.is_some()
            || parsed.resource_transition.is_some()
            || parsed.session_dir.is_some()
            || parsed.session.is_some()
            || parsed.fork.is_some()
            || parsed.mini
            || !parsed.messages.is_empty()
            || !parsed.file_args.is_empty()
        {
            eprintln!("error: package runs select their own resources and session directory; send prompts and commands via RPC");
            return EXIT_USAGE;
        }
        let launch = match crate::agent_package::prepare_launch(&name, &cwd) {
            Ok(launch) => launch,
            Err(error) => {
                eprintln!("error: {error}");
                return EXIT_RUNTIME;
            }
        };
        parsed.mode = crate::args::Mode::Rpc;
        parsed.resource_config = Some(launch.config.path().to_path_buf());
        parsed.session_dir = Some(launch.session_dir.clone());
        Some(launch)
    } else {
        None
    };
    // ---- Legacy-layout migration (flat ~/.rpi → ~/.rpi/agent/) ----
    // Best-effort; never blocks startup. Skipped when RPI_CODING_AGENT_DIR is
    // set (an explicit override is its own layout).
    let _ = crate::config::migrate_legacy_layout();
    crate::timings::time("config migrated", crate::timings::TimingNamespace::Main);

    if let Some(code) = export_if_requested(&parsed) {
        return code;
    }

    // `--list-models` is intentionally handled before credentials, session
    // restoration, and harness construction. It is a catalog inspection
    // command, so it must work for a newly installed user who has not
    // authenticated yet.
    if let Some(search) = parsed.list_models.as_deref() {
        return list_models(search, &parsed, &cwd).await;
    }

    // Dev compilation is deferred until after native session resource preflight.

    // `-r/--resume` is an interactive picker, unlike `-c/--continue` which
    // immediately opens the latest session. Resolve the picker result before
    // building the harness so cancelling does not create or modify a session.
    if let Some(code) = resolve_resume(&mut parsed, &cwd).await {
        return code;
    }

    emit_startup_warnings(&parsed);

    // ---- stdin ownership ----
    // Do NOT drain stdin when the run is an RPC/server session: stdin is the
    // JSONL command channel there (a spawned `rpi --mode rpc` child reads its
    // commands from stdin), so consuming it up-front would leave the protocol
    // loop nothing to read. `--mode rpc` and `--server` both select RunMode::Rpc.
    //
    // NOTE: the actual `read_piped_stdin()` call is deferred until *after*
    // extension load (below), because a plugin may `declare
    // {"ownsStdio":true}` — an ACP/MCP-style stdio server that owns this
    // process's stdin/stdout. Draining stdin before that plugin's `register`
    // runs would deadlock it (and the host would swallow the client handshake).
    // `--mode rpc`/`--server` are a static pre-computation (no plugin needed);
    // the plugin claim is only known once `build()` has loaded extensions.
    let wants_rpc_channel =
        parsed.mode == crate::args::Mode::Rpc || parsed.unknown_flags.contains_key("server");

    // ---- @file attachments → text (TS processFileArguments, text branch only) ----
    // Deliberately runs BEFORE the cwd adoption below: `@file` paths come from
    // the shell that launched `rpi`, so they resolve against the launch cwd no
    // matter which directory the restored session points at.
    let (file_text, file_images) = match process_file_args(&parsed.file_args, &cwd) {
        Ok(t) => t,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };

    // ---- restored-session working directory (adopted before any resource load) ----
    // A session records the cwd it was created in; restoring one must return
    // the agent to that directory, because every tool resolves relative paths
    // against the run's cwd. Adopting it here — before trust resolution,
    // extension preparation, and the harness build — makes the whole run (tool
    // env, system prompt, context files, extensions, footer) agree on one
    // working directory. `@file` args above intentionally stay launch-cwd.
    //
    // The session ROOT is frozen first, for the same reason: settings and
    // `RPI_CODING_AGENT_SESSION_DIR` may change while extensions load, and the
    // adopted cwd belongs to another project's tree. Pinning the resolved root
    // into `args` makes `prepare_extensions` and the build below read one root.
    let session_root = crate::session::configured_session_dir(&parsed, &cwd);
    parsed.session_dir = Some(session_root.clone());
    let mut startup_notices: Vec<String> = Vec::new();
    // The peek and the build both derive their selection from this frozen root,
    // so they can never inspect one session and open another.
    let selection = crate::session::select_session_in_dir(&parsed, session_root);
    let cwd_lookup = StartupSpan::start(Phase::CwdLookup);
    let restored_cwd = crate::session::peek_restored_session_cwd(&selection, &cwd).await;
    cwd_lookup.finish();
    let launch_cwd = cwd;
    let cwd = match &restored_cwd {
        Some(restored) => match &restored.adopted {
            Some(adopted) => {
                // Adopting a directory is a behaviour change the user must see:
                // tools, context files, and extensions all switch projects.
                // `-c` in the project the session was created in adopts nothing
                // (`adopted` IS `launch_cwd`), so the note is only produced for
                // a real move.
                startup_notices.extend(crate::session_cwd::moved_session_cwd_note(
                    &launch_cwd,
                    adopted,
                ));
                adopted.clone()
            }
            None => {
                startup_notices.push(crate::session_cwd::missing_session_cwd_note(
                    &restored.recorded,
                    &launch_cwd,
                ));
                launch_cwd.clone()
            }
        },
        None => launch_cwd.clone(),
    };

    // ---- provider + model resolution ----
    // Trust is resolved against the (possibly adopted) cwd: a session recorded
    // in another project must not inherit the launch directory's trust decision.
    let project_trusted = crate::session::resolve_project_trust(&parsed, &cwd);
    if !project_trusted && !crate::session_cwd::is_same_directory(&cwd, &launch_cwd) {
        startup_notices.push(crate::session_cwd::untrusted_session_cwd_note(&cwd));
    }
    // Development preflight precedes prepare_extensions: protect its registry
    // reads at orchestration too; the fact reader itself stays non-mutating.
    let _dev_resource_leases = if dev_options.is_some() {
        match crate::resource_management::host_leases(&cwd) {
            Ok(leases) => Some(leases),
            Err(error) => {
                eprintln!("error: {error}");
                return EXIT_RUNTIME;
            }
        }
    } else {
        None
    };
    // Reject a bound exact session before dev can build or stage any code.
    if dev_options.is_some() {
        if let Err(error) = crate::session::preflight_extension_startup(
            &parsed,
            &cwd,
            project_trusted,
            restored_cwd.as_ref(),
        ) {
            print_build_error(&error);
            return EXIT_RUNTIME;
        }
    }
    let dev_extension = match prepare_dev_extension(dev_options.as_ref(), &launch_cwd, &mut parsed)
    {
        Ok(extension) => extension,
        Err(code) => return code,
    };
    // Keep the normal mode and writer path until an installed frontend claims
    // stdio. The RPC child never receives this launcher-only selection.
    if dev_options.is_none()
        && can_auto_select_tui(
            &parsed,
            &argv,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        )
        && crate::install::installed_tui_library().is_some()
        && !crate::interactive_tui::has_project_appearance_overrides(&cwd, project_trusted)
    {
        if let (Some(project), Some(session_dir)) = (
            cwd.to_str(),
            parsed.session_dir.as_deref().and_then(Path::to_str),
        ) {
            let restoring = parsed.continue_session || parsed.session.is_some();
            let session = restored_cwd.as_ref().and_then(|restored| {
                restored.local_terminal_session(&launch_cwd, Path::new(session_dir))
            });
            if !restoring || session.is_some() {
                // The frontend must use this frozen workspace, even if an
                // extension changes the process cwd during registration.
                parsed.unknown_flags.insert(
                    "rpi-auto-tui-v2".into(),
                    serde_json::json!({
                        "screen": match parsed.tui_mode {
                            crate::args::TuiMode::Regular => "regular",
                            crate::args::TuiMode::Fullscreen => "fullscreen",
                        },
                        "session": session.map(|(path, _)| path),
                        "sessionId": session.map(|(_, id)| id),
                        "sessionDir": session_dir,
                        "cwd": project,
                    }),
                );
            }
        }
    }
    let extension_prepare = StartupSpan::start(Phase::ExtensionPrepare);
    let prepared =
        match prepare_cli_extensions(&parsed, &cwd, project_trusted, restored_cwd.as_ref()) {
            Ok(prepared) => prepared,
            Err(error) => {
                print_build_error(&error);
                return EXIT_RUNTIME;
            }
        };
    extension_prepare.finish();
    let model_resolve = StartupSpan::start(Phase::ModelResolve);
    let resolved = match resolve_with_extensions(
        &crate::config::AgentHome::process(),
        &parsed,
        &cwd,
        project_trusted,
        &prepared.extension_session,
    ) {
        Ok(r) => r,
        Err(e) => {
            print_resolve_error(&e);
            return match e {
                ResolveError::NoApiKey { .. } | ResolveError::Config(_) => EXIT_USAGE,
                _ => EXIT_RUNTIME,
            };
        }
    };

    model_resolve.finish();
    for warning in &resolved.compat_warnings {
        eprintln!("warning: models.json: {warning}");
    }

    // `--models <patterns>`: persist the Ctrl+P cycle scope to settings.json
    // (the same set `/scoped-models` edits). Each pattern matches catalog ids
    // case-insensitively; unmatched patterns are reported so a typo doesn't
    // silently empty the cycle.
    if let Some(patterns) = &parsed.models {
        let model_catalog = crate::provider::authenticated_catalog(&resolved);
        let mut matched: Vec<String> = Vec::new();
        for p in patterns {
            let hits: Vec<String> = model_catalog
                .iter()
                .filter(|m| m.id.eq_ignore_ascii_case(p))
                .map(|m| m.id.clone())
                .collect();
            if hits.is_empty() {
                eprintln!("warning: --models pattern \"{p}\" matched no model");
            }
            matched.extend(hits);
        }
        let mut settings = crate::settings::load_settings().unwrap_or_default();
        settings.scoped_models = if matched.is_empty() {
            None
        } else {
            Some(matched)
        };
        if let Err(e) = crate::settings::save_settings(&settings) {
            eprintln!("warning: could not save --models scope: {e}");
        }
    }

    // ---- harness build ----
    let harness_build = StartupSpan::start(Phase::HarnessBuild);
    let (harness, event_rx, mut reload_context) = match build_prepared(
        &crate::config::AgentHome::process(),
        &resolved,
        &parsed,
        &cwd,
        project_trusted,
        prepared,
    )
    .await
    {
        Ok(triple) => triple,
        Err(e) => {
            print_build_error(&e);
            return EXIT_RUNTIME;
        }
    };
    harness_build.finish();
    startup.finish();
    reload_context.dev_extension = dev_extension;
    // ---- post-load stdin claim + initial message ----
    // Extensions are loaded by `build()` (above). A plugin may have declared
    // `{"ownsStdio":true}`: this process's stdio belongs to it (an ACP/MCP stdio
    // server), so the host must neither drain stdin nor run a prompt/TUI mode
    // that writes to stdout. Only now — after load — do we know. `--mode
    // rpc`/`--server` already skipped the drain via `wants_rpc_channel`.
    let stdio_claimed = reload_context
        .extension_session
        .lock()
        .map(|session| session.owns_stdio())
        .unwrap_or(false);
    let web_requested = match parsed.unknown_flags.get("web") {
        Some(serde_json::Value::Bool(value)) => *value,
        Some(serde_json::Value::String(value)) => {
            !value.is_empty() && !value.eq_ignore_ascii_case("false")
        }
        _ => false,
    };
    let web_registered = reload_context
        .extension_session
        .lock()
        .ok()
        .and_then(|session| {
            session
                .snapshot()
                .map(|snapshot| snapshot.flags().iter().any(|flag| flag.name == "web"))
        })
        .unwrap_or(false);
    if web_requested && (!web_registered || !stdio_claimed) {
        eprintln!("error: --web requires the rpi-web server extension; it is missing, disabled, or failed to load.\nInstall it with: rpi install rpi-web --github pi-rust/rpi-extension\nThen restart with: rpi --web");
        return EXIT_USAGE;
    }
    let stdio_lifecycle = reload_context
        .extension_session
        .lock()
        .ok()
        .and_then(|session| session.action_bridge())
        .map(|bridge| bridge.stdio_lifecycle());
    if let Some(lifecycle) = &stdio_lifecycle {
        if let Err(error) = lifecycle.validate() {
            eprintln!("error: {error}");
            return EXIT_RUNTIME;
        }
    }
    // The console reads its own input one line at a time, including pipes.
    let stdin_text = if wants_rpc_channel || stdio_claimed || parsed.console() {
        None
    } else {
        read_piped_stdin()
    };

    // ---- initial message + extra messages (TS buildInitialMessage) ----
    let file_text_opt = if file_text.is_empty() {
        None
    } else {
        Some(file_text.as_str())
    };
    let (initial, extra) = build_initial_message(&parsed, stdin_text.as_deref(), file_text_opt);
    let initial = initial.or_else(|| (!file_images.is_empty()).then(String::new));

    // ---- mode dispatch (TS resolveAppMode → runPrintMode / InteractiveMode / runRpcMode) ----
    let stdin_is_tty = std::io::stdin().is_terminal();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let mode = resolve_mode(&parsed, stdin_is_tty, stdout_is_tty);

    // TS downgrades interactive → print when piped stdin is present.
    let mode = if matches!(mode, RunMode::Interactive) && stdin_text.is_some() {
        RunMode::Print
    } else {
        mode
    };

    // Debug/testing escape hatch: RPI_FORCE_TUI=1 forces interactive mode
    // (for testing the TUI in non-TTY environments).
    let mode = if std::env::var("RPI_FORCE_TUI")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        RunMode::Interactive
    } else {
        mode
    };

    // A plugin that claimed stdio owns this process's stdin/stdout: force the
    // headless Rpc lifecycle (dispatch startup events, then wait for completion)
    // and let the plugin's own protocol server read/write stdio. This is
    // authoritative — it must win over TTY detection and RPI_FORCE_TUI,
    // otherwise the host would start a TUI/print run that writes to a stream the
    // plugin owns.
    let mode = if stdio_claimed { RunMode::Rpc } else { mode };
    // ---- startup notices (restored-session cwd) ----
    // The interactive TUI renders them as transcript notes (they must survive
    // into the alternate screen); headless modes print them to stderr like the
    // other startup warnings.
    if matches!(mode, RunMode::Interactive) {
        reload_context.startup_notices = startup_notices;
    } else {
        for notice in &startup_notices {
            eprintln!("warning: {notice}");
        }
    }

    let dev_cleanup = reload_context.dev_extension.clone();
    let dev_watcher = if matches!(mode, RunMode::Interactive) {
        reload_context
            .dev_extension
            .as_ref()
            .and_then(|extension| extension.start_watcher(reload_context.mailbox.clone()))
    } else {
        None
    };

    let model_catalog = || {
        reload_context
            .catalog
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    };
    let exit_code = match mode {
        RunMode::Print => {
            // Print mode only consumes the completed reply. Keeping the receiver
            // alive buffers unread snapshots of the growing streamed message.
            drop(event_rx);
            crate::modes::print(&harness, &parsed, initial, &extra, file_images).await
        }
        RunMode::Json => {
            crate::modes::json(
                &harness,
                &parsed,
                initial.clone(),
                &extra,
                file_images.clone(),
                Some(event_rx),
            )
            .await
        }
        RunMode::Interactive => {
            crate::modes::interactive(
                &harness,
                Some(event_rx),
                &parsed,
                model_catalog(),
                crate::modes::InteractiveStartup {
                    initial: initial.clone(),
                    extra_messages: &extra,
                    initial_images: file_images.clone(),
                    theme: if parsed.no_themes {
                        None
                    } else {
                        parsed.theme.as_deref().or(resolved.theme.as_deref())
                    },
                    no_themes: parsed.no_themes,
                },
                &reload_context,
            )
            .await
        }
        RunMode::Rpc => {
            // Headless lifecycle (P0): no TUI, but a session still starts/ends —
            // extensions (e.g. rpi-server) auto-start on SessionStart and clean
            // up on SessionShutdown, exactly as in interactive mode. This is why
            // `rpi --server` works headless: the SessionStart hook fires and the
            // extension brings up the TCP server.
            let before_start = StartupSpan::start(Phase::BeforeStartHooks);
            let veto = crate::session::dispatch_session_event_async(
                &reload_context,
                rpi_plugin_sdk::EventTag::BeforeTuiStart,
            )
            .await;
            before_start.finish();
            if let Some(reason) = veto {
                eprintln!("[rpi] startup vetoed by extension: {reason}");
                EXIT_VETOED
            } else {
                let session_start = StartupSpan::start(Phase::SessionStartHooks);
                if let Some(reason) = crate::session::dispatch_session_event_async(
                    &reload_context,
                    rpi_plugin_sdk::EventTag::SessionStart,
                )
                .await
                {
                    tracing::warn!(
                        "[rpi] extension vetoed SessionStart (headless, advisory): {reason}"
                    );
                }
                session_start.finish();

                let code = if parsed.unknown_flags.contains_key("server") || stdio_claimed {
                    // The extension owns the process's I/O. Dispatch
                    // SessionShutdown before unloading it on exit.
                    let termination = stdio_claimed.then(stdio_termination_signal);
                    eprintln!(
                        "[rpi] running in headless mode (no TUI); extension owns stdio; Ctrl+C to stop"
                    );
                    if let Some(termination) = termination {
                        let lifecycle = stdio_lifecycle
                            .as_ref()
                            .expect("stdio owner requires an action bridge");
                        tokio::select! {
                            code = lifecycle.wait() => code,
                            _ = tokio::signal::ctrl_c() => 0,
                            _ = termination => 0,
                        }
                    } else {
                        let _ = tokio::signal::ctrl_c().await;
                        0
                    }
                } else {
                    // `--mode rpc`: JSONL command loop over stdio — the
                    // server-side agent that rpi-server spawns and that
                    // `rpi --connect` talks to. The extension `UiDialog`
                    // mailbox is bridged over the same channel so a permission
                    // gate can ask the client mid-run.
                    // Release the extension session lock before the RPC loop awaits.
                    // ToolCall hooks need the same lock to dispatch approvals.
                    let oauth_snapshot = {
                        let session = reload_context.extension_session.lock().unwrap();
                        session.snapshot_arc()
                    };
                    crate::modes::rpc_with_durable_home(
                        &harness,
                        Some(event_rx),
                        model_catalog(),
                        crate::modes::RpcOptions {
                            ui_dialog: reload_context.ui_dialog.clone(),
                            oauth_snapshot,
                            extension_session: Some(reload_context.extension_session.clone()),
                            message_updates: parsed.rpc_message_updates,
                            native_durable: parsed.native_durable,
                            home: reload_context.home.clone(),
                            reload: Some(reload_context.clone()),
                        },
                    )
                    .await
                };

                if let Some(reason) = crate::session::dispatch_session_event_async(
                    &reload_context,
                    rpi_plugin_sdk::EventTag::SessionShutdown,
                )
                .await
                {
                    tracing::warn!(
                        "[rpi] extension vetoed SessionShutdown (ignored, closing): {reason}"
                    );
                }
                code
            }
        }
    };

    if let Some(dev) = &dev_cleanup {
        dev.stop_watcher();
    }
    if let Some(watcher) = dev_watcher {
        let _ = watcher.join();
    }
    drop(reload_context);
    drop(harness);
    if let Some(dev) = dev_cleanup {
        dev.cleanup();
    }
    exit_code
}

fn can_auto_select_tui(parsed: &Args, argv: &[String], stdin_tty: bool, stdout_tty: bool) -> bool {
    if parsed.native_tui
        || !stdin_tty
        || !stdout_tty
        || !matches!(
            resolve_mode(parsed, stdin_tty, stdout_tty),
            RunMode::Interactive
        )
        || !parsed.unknown_flags.is_empty()
        || !parsed.messages.is_empty()
        || !parsed.file_args.is_empty()
        || !parsed.ignored.is_empty()
        || [
            parsed.continue_session,
            parsed.session.is_some(),
            parsed.no_session,
        ]
        .into_iter()
        .filter(|selected| *selected)
        .count()
            > 1
    {
        return false;
    }

    // Admit only options understood by the frontend. Future native options
    // automatically keep native behavior until the frontend supports them.
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
        match flag {
            "--model"
            | "--provider"
            | "--models"
            | "--base-url"
            | "--thinking"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--session"
            | "--session-dir"
            | "--tui-mode"
            | "--tui-footer"
            | "--tools"
            | "-t"
            | "--exclude-tools"
            | "-xt" => {
                if inline.is_none()
                    && !args
                        .next()
                        .is_some_and(|value| !value.starts_with('-') || value == "-")
                {
                    return false;
                }
            }
            "--continue"
            | "-c"
            | "--resume"
            | "-r"
            | "--offline"
            | "--approve"
            | "-a"
            | "--no-approve"
            | "-na"
            | "--no-skills"
            | "-ns"
            | "--no-prompt-templates"
            | "-np"
            | "--no-context-files"
            | "-nc"
            | "--no-tools"
            | "-nt"
            | "--no-builtin-tools"
            | "-nbt"
            | "--native-durable"
            | "--no-native-durable"
            | "--no-session"
                if inline.is_none() => {}
            _ => return false,
        }
    }
    true
}

fn handle_parse_short_circuits(parsed: &Args) -> Option<i32> {
    // ---- --help / --version short-circuit (before any heavy work) ----
    if parsed.help {
        print_help();
        return Some(0);
    }
    if parsed.version {
        print_version();
        return Some(0);
    }

    // ---- Parse errors → help + usage exit ----
    if !parsed.errors.is_empty() {
        for err in &parsed.errors {
            eprintln!("error: {err}");
        }
        eprintln!();
        print_help();
        return Some(EXIT_USAGE);
    }

    None
}

fn resolve_cwd() -> Result<std::path::PathBuf, i32> {
    std::env::current_dir().map_err(|error| {
        eprintln!("error: could not determine the current directory: {error}");
        EXIT_USAGE
    })
}

fn set_workspace_trust(args: &[String]) -> i32 {
    let value = match args {
        [] => Some(true),
        [arg] if matches!(arg.as_str(), "yes" | "y" | "true") => Some(true),
        [arg] if matches!(arg.as_str(), "no" | "n" | "false") => Some(false),
        [arg] if matches!(arg.as_str(), "clear" | "reset" | "none") => None,
        [arg] if matches!(arg.as_str(), "--help" | "-h") => {
            println!("Usage: rpi trust [yes|no|clear]");
            return 0;
        }
        _ => {
            eprintln!("Usage: rpi trust [yes|no|clear]");
            return EXIT_USAGE;
        }
    };
    let cwd = match resolve_cwd() {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    match crate::config::set_project_trust(&cwd, value) {
        Ok(()) => {
            println!("{}", serde_json::json!({"trusted":value}));
            0
        }
        Err(error) => {
            eprintln!("error: {error}");
            EXIT_RUNTIME
        }
    }
}

fn export_if_requested(parsed: &Args) -> Option<i32> {
    let input = parsed.export.as_deref()?;
    let output = parsed
        .messages
        .first()
        .map(Path::new)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            let stem = input
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("session");
            Path::new(&format!("rpi-session-{stem}.html")).to_path_buf()
        });

    match crate::export::export_file(input, &output) {
        Ok(()) => {
            println!("Exported to: {}", output.display());
            Some(0)
        }
        Err(error) => {
            eprintln!("error: {error}");
            Some(EXIT_RUNTIME)
        }
    }
}

fn prepare_dev_extension(
    options: Option<&crate::dev_extension::DevOptions>,
    cwd: &Path,
    parsed: &mut Args,
) -> Result<Option<std::sync::Arc<crate::dev_extension::DevExtension>>, i32> {
    let Some(options) = options else {
        return Ok(None);
    };

    match crate::dev_extension::DevExtension::detect(cwd, options) {
        Ok(extension) => match extension.prepare_initial(parsed) {
            Ok(extension) => Ok(Some(extension)),
            Err(error) => {
                eprintln!("error: initial extension preparation failed: {error}");
                Err(EXIT_RUNTIME)
            }
        },
        Err(error) => {
            // No Cargo cdylib found: degrade to skills-only mode.
            eprintln!("dev: {error}");
            eprintln!("dev: no Cargo cdylib found; running in skills-only mode");
            parsed.no_extensions = true;
            parsed.extensions_dir.clear();
            parsed.extension.clear();
            if options.local_only {
                parsed.dev_local_only = true;
            }
            Ok(None)
        }
    }
}

async fn resolve_resume(parsed: &mut Args, cwd: &Path) -> Option<i32> {
    if !parsed.resume {
        return None;
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!("error: --resume requires an interactive terminal");
        return Some(EXIT_USAGE);
    }

    let session_dir = crate::session::configured_session_dir(parsed, cwd);
    match crate::resume_picker::select_in_dir(cwd, &session_dir).await {
        Ok(Some(path)) => {
            parsed.resume = false;
            parsed.session = Some(path);
            parsed.session_dir = Some(session_dir);
            None
        }
        Ok(None) => Some(0),
        Err(error) => {
            eprintln!("error: {error}");
            Some(EXIT_RUNTIME)
        }
    }
}

pub(crate) fn emit_startup_warnings(parsed: &Args) {
    // ---- Startup warnings (ignored-but-recognized flags) ----
    if parsed.verbose {
        for warn in &parsed.ignored {
            eprintln!("warning: {warn}");
        }
    }
    if parsed.no_themes && parsed.theme.is_some() {
        eprintln!("warning: --no-themes overrides --theme; using the built-in default theme");
    }
}

/// Print the merged model catalog, optionally filtered by a case-insensitive
/// fuzzy-ish substring over provider, id, and display name.
async fn list_models(search: &str, args: &Args, cwd: &Path) -> i32 {
    let trusted = crate::session::resolve_project_trust(args, cwd);
    let prepared =
        match prepare_extensions(&crate::config::AgentHome::process(), args, cwd, trusted) {
            Ok(prepared) => prepared,
            Err(error) => {
                print_build_error(&error);
                return EXIT_RUNTIME;
            }
        };
    let manifests = crate::provider::manifests_from_session(&prepared.extension_session);
    let home = crate::config::AgentHome::process();
    let catalog = match crate::provider::catalog_with_diagnostics(&home, &manifests) {
        Ok((models, warnings)) => {
            for warning in warnings {
                eprintln!("warning: models.json: {warning}");
            }
            models
        }
        Err(error) => {
            eprintln!("warning: could not load models.json: {error}");
            Vec::new()
        }
    };
    let needle = search.trim().to_ascii_lowercase();
    let mut models: Vec<_> = catalog
        .into_iter()
        .filter(|model| {
            needle.is_empty()
                || format!("{} {} {}", model.provider, model.id, model.name)
                    .to_ascii_lowercase()
                    .contains(&needle)
        })
        .collect();
    if models.is_empty() {
        if needle.is_empty() {
            println!("{}", crate::auth_guidance::no_models_available_message());
        } else {
            println!("No models matching \"{search}\"");
        }
        return 0;
    }

    fn format_tokens(value: u64) -> String {
        if value >= 1_000_000 {
            let whole = value.is_multiple_of(1_000_000);
            if whole {
                format!("{}M", value / 1_000_000)
            } else {
                format!("{:.1}M", value as f64 / 1_000_000.0)
            }
        } else if value >= 1_000 {
            let whole = value.is_multiple_of(1_000);
            if whole {
                format!("{}K", value / 1_000)
            } else {
                format!("{:.1}K", value as f64 / 1_000.0)
            }
        } else {
            value.to_string()
        }
    }

    let rows: Vec<_> = models
        .drain(..)
        .map(|model| {
            let images = model
                .input
                .iter()
                .any(|input| matches!(input, rpi_ai::InputModality::Image));
            (
                model.provider,
                model.id,
                format_tokens(model.context_window),
                format_tokens(model.max_tokens),
                if model.reasoning { "yes" } else { "no" }.to_string(),
                if images { "yes" } else { "no" }.to_string(),
            )
        })
        .collect();
    let widths = (
        rows.iter().map(|r| r.0.len()).max().unwrap_or(8).max(8),
        rows.iter().map(|r| r.1.len()).max().unwrap_or(5).max(5),
        rows.iter().map(|r| r.2.len()).max().unwrap_or(7).max(7),
        rows.iter().map(|r| r.3.len()).max().unwrap_or(7).max(7),
        rows.iter().map(|r| r.4.len()).max().unwrap_or(8).max(8),
        rows.iter().map(|r| r.5.len()).max().unwrap_or(6).max(6),
    );
    println!(
        "{:provider$}  {:model$}  {:context$}  {:max_out$}  {:thinking$}  {:images$}",
        "provider",
        "model",
        "context",
        "max-out",
        "thinking",
        "images",
        provider = widths.0,
        model = widths.1,
        context = widths.2,
        max_out = widths.3,
        thinking = widths.4,
        images = widths.5,
    );
    for row in rows {
        println!(
            "{:provider$}  {:model$}  {:context$}  {:max_out$}  {:thinking$}  {:images$}",
            row.0,
            row.1,
            row.2,
            row.3,
            row.4,
            row.5,
            provider = widths.0,
            model = widths.1,
            context = widths.2,
            max_out = widths.3,
            thinking = widths.4,
            images = widths.5,
        );
    }
    0
}

/// Read piped stdin into a string. Mirrors TS `readPipedStdin`: returns `None`
/// when stdin is a TTY (interactive), else the trimmed stdin text (empty ⇒
/// `None`).
///
/// NOTE: if stdin is *not* a TTY but no bytes arrive (e.g. `pi < /dev/null`),
/// this returns `None` (empty), which is what TS does too (`data.trim() || undefined`).
fn read_piped_stdin() -> Option<String> {
    // Debug/testing escape hatch: RPI_SKIP_STDIN=1 skips reading piped stdin
    // (avoids blocking on non-TTY stdin in automated environments).
    if std::env::var("RPI_SKIP_STDIN")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        return None;
    }
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut buf = String::new();
    match std::io::stdin().read_to_string(&mut buf) {
        Ok(_) => {
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(_) => None,
    }
}

/// Expand `@file` attachments into prompt text. Mirrors the *text* branch of
/// TS `processFileArguments`: each readable text file is wrapped in
/// `<file name="...">\n<contents>\n</file>\n` and concatenated.
///
/// Paths are resolved relative to `cwd` (the TS uses `resolve(readPath, cwd)`).
pub(crate) fn process_file_args(
    file_args: &[std::path::PathBuf],
    cwd: &Path,
) -> Result<(String, Vec<ImageContent>), String> {
    let mut text = String::new();
    let mut images = Vec::new();
    for rel in file_args {
        let abs = if rel.is_absolute() {
            rel.clone()
        } else {
            cwd.join(rel)
        };
        if !abs.exists() {
            return Err(format!("file not found: {}", abs.display()));
        }
        let bytes = std::fs::read(&abs)
            .map_err(|e| format!("could not read file {}: {e}", abs.display()))?;
        if let Some(image) = image_content_from_bytes(&bytes) {
            images.push(image);
        } else {
            let content = String::from_utf8(bytes).map_err(|_| {
                format!(
                    "file is not valid UTF-8 text or a supported image: {}",
                    abs.display()
                )
            })?;
            text.push_str(&format!(
                "<file name=\"{}\">\n{}\n</file>\n",
                abs.display(),
                content
            ));
        }
    }
    Ok((text, images))
}

pub(crate) fn image_content_from_path(path: &Path) -> Result<Option<ImageContent>, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("could not read file {}: {e}", path.display()))?;
    Ok(image_content_from_bytes(&bytes))
}

fn image_content_from_bytes(bytes: &[u8]) -> Option<ImageContent> {
    let mime_type = rpi_tools::detect_supported_image_mime_type(bytes)?;
    Some(ImageContent {
        kind: ImageContentType,
        data: rpi_tools::encode_base64(bytes).into(),
        mime_type: mime_type.to_string(),
    })
}

/// Build the initial prompt + the remaining extra messages. Mirrors TS
/// `buildInitialMessage`: `[stdinContent, fileText, messages[0]].join("")` is
/// the initial message; `messages[1..]` are the follow-up prompts.
///
/// Returns `(initial: Option<String>, extra: Vec<String>)`.
fn build_initial_message(
    parsed: &Args,
    stdin: Option<&str>,
    file_text: Option<&str>,
) -> (Option<String>, Vec<String>) {
    let mut extra = parsed.messages.clone();
    let mut parts: Vec<String> = Vec::new();
    if let Some(s) = stdin {
        parts.push(s.to_string());
    }
    if let Some(t) = file_text {
        parts.push(t.to_string());
    }
    // Pull the first positional message into the initial prompt (TS `.shift()`).
    if !extra.is_empty() {
        parts.push(extra.remove(0));
    }
    let initial = if parts.is_empty() {
        None
    } else {
        Some(parts.join(""))
    };
    (initial, extra)
}

#[cfg(unix)]
pub(crate) fn mini_input(
    args: &mut Args,
    file_text: String,
    images: Vec<ImageContent>,
) -> crate::mini::Input {
    let mut messages = std::mem::take(&mut args.messages).into_iter();
    let mut parts = read_piped_stdin()
        .into_iter()
        .chain((!file_text.is_empty()).then_some(file_text))
        .chain(messages.next());
    let initial = parts.next().map(|mut text| {
        for part in parts {
            text.push_str(&part);
        }
        text
    });
    let prompts = initial
        .or_else(|| (!images.is_empty()).then(String::new))
        .into_iter()
        .chain(messages)
        .collect();
    crate::mini::Input { prompts, images }
}

/// Format a model-resolution error with env-specific guidance.
pub(crate) fn resolve_error_message(e: &ResolveError) -> String {
    match e {
        ResolveError::NoApiKey { hint } => {
            format!("error: {e}\n\nProvide credentials via one of: {hint}.")
        }
        ResolveError::Config(_) => format!(
            "error: {e}\n\nCheck ~/.rpi/auth.json / ~/.rpi/models.json (set RPI_CODING_AGENT_DIR to relocate)."
        ),
        _ => format!("error: {e}"),
    }
}

fn print_resolve_error(e: &ResolveError) {
    eprintln!("{}", resolve_error_message(e));
}

/// Print a harness-build error with flag-specific guidance for restore requests.
fn print_build_error(e: &BuildError) {
    match e {
        BuildError::SessionNotFound { .. } => {
            eprintln!("error: {e}");
            eprintln!();
            eprintln!("List saved sessions with the /session command in interactive mode.");
        }
        _ => eprintln!("error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::Args;

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_owner_observes_unix_termination_signals() {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::time::timeout;

        const CHILD: &str = "RPI_TEST_STDIO_TERMINATION_CHILD";
        const READY: &str = "stdio termination handlers installed";
        if std::env::var_os(CHILD).is_some() {
            let signal = stdio_termination_signal();
            println!("{READY}");
            signal.await;
            return;
        }

        // Send real signals to an isolated test process, not the test runner.
        for signal in [Signal::SIGTERM, Signal::SIGHUP] {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::tests::stdio_owner_observes_unix_termination_signals",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            timeout(Duration::from_secs(10), async {
                loop {
                    let line = output
                        .next_line()
                        .await
                        .unwrap()
                        .expect("missing signal listener");
                    if line.ends_with(READY) {
                        break;
                    }
                }
                kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
                assert!(
                    child.wait().await.unwrap().success(),
                    "{signal} must permit shutdown"
                );
            })
            .await
            .unwrap_or_else(|_| panic!("stdio owner did not respond to {signal}"));
        }
    }

    #[test]
    fn auto_tui_keeps_native_modes_and_unmapped_arguments() {
        for args in [
            vec![],
            vec!["--resume", "--tui-mode=regular"],
            vec!["--continue", "--model", "test-model", "--no-approve"],
        ] {
            let argv: Vec<_> = args.into_iter().map(str::to_owned).collect();
            let parsed = parse_args(&argv);
            assert!(can_auto_select_tui(&parsed, &argv, true, true), "{argv:?}");
            assert!(!can_auto_select_tui(&parsed, &argv, false, true));
            assert!(!can_auto_select_tui(&parsed, &argv, true, false));
        }
        for args in [
            vec!["--native-tui"],
            vec!["--console"],
            vec!["--mode", "rpc"],
            vec!["--host=work"],
            vec!["--tui"],
            vec!["--web"],
            vec!["--no-extensions"],
            vec!["--resource-config", "resources.json"],
            vec!["--project-only"],
            vec!["--theme", "custom"],
            vec!["hello"],
            vec!["@notes.md"],
            vec!["--fork", "saved"],
            vec!["--session-id", "id"],
            vec!["--continue", "--no-session"],
        ] {
            let argv: Vec<_> = args.into_iter().map(str::to_owned).collect();
            let parsed = parse_args(&argv);
            assert!(!can_auto_select_tui(&parsed, &argv, true, true), "{argv:?}");
        }
    }

    #[test]
    fn take_flag_value_supports_both_spellings() {
        let argv = vec![
            "--connect".to_string(),
            "127.0.0.1:9899".to_string(),
            "--token".to_string(),
            "abc".to_string(),
        ];
        assert_eq!(
            take_flag_value(&argv, "--connect").as_deref(),
            Some("127.0.0.1:9899")
        );
        assert_eq!(take_flag_value(&argv, "--token").as_deref(), Some("abc"));
        assert_eq!(take_flag_value(&argv, "--missing"), None);

        let inline = vec!["--connect=1.2.3.4:1".to_string()];
        assert_eq!(
            take_flag_value(&inline, "--connect").as_deref(),
            Some("1.2.3.4:1")
        );
    }

    #[test]
    fn connect_token_prefers_the_flag_over_the_env_var() {
        // The flag wins regardless of any RPI_SERVER_TOKEN in the environment.
        let argv = vec!["--token".to_string(), "flag-token".to_string()];
        assert_eq!(resolve_connect_token(&argv).as_deref(), Some("flag-token"));
    }

    #[test]
    fn build_initial_combines_stdin_file_and_first_message() {
        let mut args = Args::default();
        args.messages = vec!["first".into(), "second".into(), "third".into()];
        let (initial, extra) =
            build_initial_message(&args, Some("stdin-text"), Some("<file>...</file>"));
        assert_eq!(initial.as_deref(), Some("stdin-text<file>...</file>first"));
        assert_eq!(extra, vec!["second".to_string(), "third".to_string()]);
    }

    #[test]
    fn build_initial_with_no_messages_uses_stdin_and_file_only() {
        let args = Args::default();
        let (initial, extra) =
            build_initial_message(&args, Some("only-stdin"), Some("<file>x</file>"));
        assert_eq!(initial.as_deref(), Some("only-stdin<file>x</file>"));
        assert!(extra.is_empty());
    }

    #[test]
    fn build_initial_none_when_all_empty() {
        let args = Args::default();
        let (initial, extra) = build_initial_message(&args, None, None);
        assert!(initial.is_none());
        assert!(extra.is_empty());
    }

    #[test]
    fn build_initial_shifts_only_first_message() {
        let mut args = Args::default();
        args.messages = vec!["a".into(), "b".into()];
        let (initial, extra) = build_initial_message(&args, None, None);
        assert_eq!(initial.as_deref(), Some("a"));
        assert_eq!(extra, vec!["b".to_string()]);
    }

    #[test]
    fn process_file_args_attaches_supported_images() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.bin");
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&[0; 13]);
        std::fs::write(&path, png).unwrap();
        let (text, images) = process_file_args(&[path], dir.path()).unwrap();
        assert!(text.is_empty());
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert!(!images[0].data.is_empty());
    }

    #[test]
    fn image_content_from_path_reports_supported_mime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop.png");
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&[0; 13]);
        std::fs::write(&path, png).unwrap();
        let image = image_content_from_path(&path).unwrap().unwrap();
        assert_eq!(image.mime_type, "image/png");
    }
}
