//! Early CLI entry for native Host areas.

const HELP: &str = "Usage: rpi --native-host [area] [--agent name] [--mode json|rpc]\n       rpi --native-host --restore-areas\n\nJoin the native Host for an area, starting it on first use. The default\narea is configured in $RPI_CODING_AGENT_DIR/host.json. macOS only.\nUse --mode json to report the selected Host and Session.\nUse --restore-areas to start the initialized daemons listed in restoreAreas.";

#[derive(Clone, Copy)]
enum Mode {
    Terminal,
    Json,
    Rpc,
}

pub(crate) async fn run(argv: &[String]) -> i32 {
    if matches!(argv, [flag, help] if flag == "--host" && matches!(help.as_str(), "-h" | "--help"))
    {
        println!("{HELP}");
        return 0;
    }
    if matches!(argv, [host, restore] if host == "--host" && restore == "--restore-areas") {
        #[cfg(target_os = "macos")]
        match super::area::restore_configured_areas().await {
            Ok(all_ready) => return i32::from(!all_ready),
            Err(error) => eprintln!("error: {error}"),
        }
        #[cfg(not(target_os = "macos"))]
        eprintln!("error: detached Host areas are currently supported on macOS");
        return 1;
    }
    let Some((name, agent, mode)) = parse(argv) else {
        eprintln!("{HELP}");
        return 2;
    };
    #[cfg(not(target_os = "macos"))]
    let result: Result<(), String> = {
        let _ = (name, agent, mode);
        Err("detached Host areas are currently supported on macOS".into())
    };
    #[cfg(target_os = "macos")]
    let result = enter(name, agent, mode).await;
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) async fn run_default_terminal(prefer_extension: bool) -> Option<i32> {
    let result = match super::area::join_default_terminal().await {
        Ok(Some(connection)) => {
            if prefer_extension {
                match run_installed_area_terminal(&connection).await {
                    Ok(Some(code)) => return Some(code),
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("area terminal: {error}");
                        return Some(1);
                    }
                }
            }
            super::area_terminal::run(connection, false, !prefer_extension).await
        }
        Ok(None) => return None,
        Err(error) => Err(error),
    };
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    })
}

// Load only the globally installed frontend. This launcher has no model, tool set,
// transcript writer or local harness. The area RPC connection owns all of them.
#[cfg(target_os = "macos")]
async fn run_installed_area_terminal(
    connection: &super::area::Connection,
) -> Result<Option<i32>, String> {
    use rpi_extensions::{ActionBridge, ToolCallContext};
    use std::sync::Arc;
    if crate::install::installed_tui_library().is_none() {
        return Ok(None);
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let leases = crate::resource_management::host_leases(&cwd)?;
    let publication = crate::resource_management::startup_publication_leases(
        &crate::config::AgentHome::process(),
        &cwd,
    )?;
    let Some(library) = crate::install::installed_tui_library() else {
        return Ok(None);
    };
    let flags = [(
        "rpi-auto-area-v1".into(),
        serde_json::json!({
            "name":connection.name, "host":connection.control.host_id.to_string(),
            "agent":connection.agent_id.to_string(), "session":connection.session_id,
            "cwd":cwd.to_str(),
        }),
    )]
    .into_iter()
    .collect();
    let runtime = tokio::runtime::Handle::current();
    let (actions, _) = crate::extensions_actions::HarnessActionHost::new_empty(
        Vec::new(),
        cwd.clone(),
        runtime.clone(),
        flags,
        ToolCallContext::new(cwd.to_string_lossy()),
    );
    let bridge = ActionBridge::new(runtime.clone(), Arc::new(actions));
    let ledger = super::cli_cleanup::PluginCleanupLedger::new();
    let diagnostics = ledger.clone();
    let code = tokio::task::spawn_blocking(move || -> Result<Option<i32>, String> {
        let lifecycle = bridge.stdio_lifecycle();
        let session = rpi_extensions::load_session_mixed_guarded(
            &[],
            &[library],
            diagnostics,
            Some(bridge),
            Some(leases),
        );
        drop(publication);
        if !session.owns_stdio() {
            return Ok(None);
        }
        lifecycle.validate()?;
        let snapshot = session
            .snapshot()
            .ok_or("area frontend registration missing")?;
        if !rpi_extensions::dispatch_empty_event(snapshot, rpi_plugin_sdk::EventTag::SessionStart) {
            return Err("area frontend start handler missing".into());
        }
        let code = runtime.block_on(async {
            tokio::select! {code=lifecycle.wait()=>code, _=tokio::signal::ctrl_c()=>0}
        });
        rpi_extensions::dispatch_empty_event(snapshot, rpi_plugin_sdk::EventTag::SessionShutdown);
        session.begin_shutdown();
        Ok(Some(code))
    })
    .await
    .map_err(|e| e.to_string())?;
    ledger
        .wait_plugins_released()
        .await
        .map_err(|e| e.to_string())?;
    code
}

pub(super) fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && matches!(name.as_bytes()[0], b'a'..=b'z' | b'0'..=b'9')
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

fn parse(argv: &[String]) -> Option<(Option<String>, Option<String>, Mode)> {
    let (flag, mut rest) = argv.split_first()?;
    let area = if let Some(value) = flag.strip_prefix("--host=") {
        Some(value.to_owned())
    } else if let [name, tail @ ..] = rest {
        if name.starts_with('-') {
            None
        } else {
            rest = tail;
            Some(name.clone())
        }
    } else {
        None
    };
    let mut agent = None;
    let mut mode = Mode::Terminal;
    for option in rest.chunks(2) {
        match option {
            [flag, value] if flag == "--agent" && agent.is_none() && valid_name(value) => {
                agent = Some(value.clone());
            }
            [flag, value] if flag == "--mode" && matches!(mode, Mode::Terminal) => {
                mode = match value.as_str() {
                    "json" => Mode::Json,
                    "rpc" => Mode::Rpc,
                    _ => return None,
                };
            }
            _ => return None,
        }
    }
    Some((area, agent, mode))
}

#[cfg(target_os = "macos")]
async fn enter(name: Option<String>, agent: Option<String>, mode: Mode) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let connection = super::area::join(name, agent.as_deref(), cwd).await?;
    let host = connection.client.welcome();
    if matches!(mode, Mode::Json) {
        use std::io::Write;
        let state = serde_json::json!({
            "area":connection.name, "hostId":host.host_id, "epoch":host.epoch,
            "agentId":connection.agent_id, "sessionId":connection.session_id,
            "sessionPath":connection.session_path, "configPath":connection.config_path,
        });
        writeln!(std::io::stdout().lock(), "{state}").map_err(|e| e.to_string())?;
    } else {
        return super::area_terminal::run(connection, matches!(mode, Mode::Rpc), true).await;
    }
    Ok(())
}
