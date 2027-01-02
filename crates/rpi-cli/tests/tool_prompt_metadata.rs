//! Build `plugin-stub` before running this test to exercise the real native ABI.
use rpi_cli::args::Args;
use rpi_cli::session::{build, reload_extension_resources, reload_extension_resources_preserving};

#[test]
fn explicit_tool_prompts_follow_startup_reload_and_tool_filtering() {
    const CHILD: &str = "RPI_TOOL_PROMPT_METADATA_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let executable = std::env::current_exe().unwrap();
        let library = if let Some(path) = std::env::var_os("RPI_PLUGIN_STUB_PATH") {
            let path =
                std::fs::canonicalize(path).expect("explicit plugin-stub artifact must exist");
            assert!(
                path.is_file(),
                "explicit plugin-stub artifact must be a file"
            );
            path
        } else {
            let profile = executable.parent().unwrap().parent().unwrap();
            let path = profile.join(if cfg!(windows) {
                "plugin_stub.dll"
            } else if cfg!(target_os = "macos") {
                "libplugin_stub.dylib"
            } else {
                "libplugin_stub.so"
            });
            if !path.is_file() {
                eprintln!("SKIP: build plugin-stub before running tool_prompt_metadata");
                return;
            }
            path
        };
        // Lazy discovery is an opt-in contract for static tools. Keep the
        // live registration fixture in its own eagerly loaded process.
        for (lazy, live, policy) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(&executable);
            command
                .env_remove("RPI_PLUGIN_STUB_CONTEXT")
                .env_remove("RPI_PLUGIN_STUB_POLICY")
                .env_remove("RPI_PLUGIN_STUB_LAZY_TOOLS")
                .env_remove("RPI_PLUGIN_STUB_LIVE_FIXTURE")
                .env_remove("RPI_PLUGIN_STUB_REGISTRATION_LOG");
            if policy {
                command.env("RPI_PLUGIN_STUB_POLICY", "1");
            }
            if live {
                command
                    .env("RPI_PLUGIN_STUB_LIVE_FIXTURE", "1")
                    .env("RPI_PLUGIN_STUB_CONTEXT", "1");
            }
            let log = temp.path().join("registrations");
            if lazy {
                command
                    .env("RPI_PLUGIN_STUB_LAZY_TOOLS", "1")
                    .env("RPI_PLUGIN_STUB_REGISTRATION_LOG", &log);
            }
            let output = command
                .args([
                    "--exact",
                    "explicit_tool_prompts_follow_startup_reload_and_tool_filtering",
                    "--nocapture",
                ])
                .env(CHILD, &library)
                .env("RPI_CODING_AGENT_DIR", temp.path())
                .env_remove("RPI_EXTENSIONS_DIR")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if lazy {
                assert_eq!(
                    std::fs::read_to_string(log).unwrap().lines().count(),
                    1,
                    "reload and filtering use the cached tool metadata"
                );
            }
        }
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let cwd = tempfile::tempdir().unwrap();
            let resolved = rpi_cli::provider::resolve(
                &rpi_cli::config::AgentHome::process(),
                Some("anthropic"),
                Some(rpi_cli::provider::DEFAULT_MODEL_ID),
                None,
                Some("local-test-key"),
                None,
            )
            .unwrap();
            let live_fixture = std::env::var_os("RPI_PLUGIN_STUB_LIVE_FIXTURE").is_some();
            let mut selected = vec!["echo".into()];
            if live_fixture {
                selected.extend(["live_echo".into(), "live_peer".into()]);
            }
            let args = Args {
                no_session: true,
                no_context_files: true,
                no_skills: true,
                no_prompt_templates: true,
                dev_local_only: true,
                tools: Some(selected),
                extension: vec![std::env::var_os(CHILD).unwrap().into()],
                ..Default::default()
            };
            let (harness, _events, mut context) = build(
                &rpi_cli::config::AgentHome::process(),
                &resolved,
                &args,
                cwd.path(),
                true,
            )
            .await
            .unwrap();
            let snippet = "- echo  — Echo the supplied text";
            let rule = "Use echo only when an echo is requested";
            let prompt = harness.get_system_prompt().await.unwrap().unwrap();
            assert!(prompt.contains(snippet), "{prompt}");
            assert_eq!(prompt.matches(rule).count(), 1);
            let tools = harness.get_tools().await.unwrap();
            let echo = tools
                .iter()
                .find(|tool| tool.tool.schema().name == "echo")
                .unwrap();
            assert!(echo.tool.schema().description.contains("Echoes back"));
            let registry = harness.tool_registry_snapshot().unwrap();
            assert_eq!(registry.loadout.prompt_guidelines("echo"), [rule]);
            let catalog = registry.catalog(false, true);
            let item = catalog.as_array().unwrap().iter().find(|t| t["name"] == "echo").unwrap();
            assert_eq!(item["promptSnippet"], "Echo the supplied text");
            assert_eq!(item["promptGuidelines"], serde_json::json!([rule]));
            assert_eq!(item["executionMode"], "parallel");
            drop(registry);
            if std::env::var_os("RPI_PLUGIN_STUB_POLICY").is_some() {
                use serde_json::json;
                for (text, error, expected) in [
                    ("rewrite", false, "transformed"),
                    ("deny", true, "fixture denied"),
                    ("invalid", true, "text"),
                    ("original", false, "original"),
                ] {
                    let call = serde_json::from_value(
                        json!({"id":text,"name":"echo","arguments":{"text":text}}),
                    )
                    .unwrap();
                    let (result, is_error) = harness
                        .call_session_tool(
                            call,
                            echo.tool.clone(),
                            harness.session_id(),
                            Default::default(),
                        )
                        .await
                        .unwrap();
                    let content = serde_json::to_string(&result.content).unwrap();
                    assert_eq!(error, is_error, "{content}");
                    assert!(content.contains(expected), "{content}");
                }
                let lane = harness.lane("main");
                let leaf = lane.get_leaf_id().await.unwrap();
                assert!(lane
                    .prompt_text("deny", vec![])
                    .await
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("fixture denied"));
                assert!(lane.compact(None).await.is_err());
                assert!(lane.navigate_tree(None, false, None, None).await.is_err());
                assert_eq!(lane.get_leaf_id().await.unwrap(), leaf);
                assert_eq!(
                    harness
                        .check_operation(
                            "before_user_bash",
                            json!({"command":"ignored"}),
                            Default::default()
                        )
                        .await
                        .unwrap(),
                    Some(json!("handled by fixture"))
                );
                return;
            }
            let previous = if live_fixture {
                let echo = echo.tool.clone();
                let budget = echo
                    .execute(
                        "usage",
                        serde_json::json!({"text":"usage","liveFixture":"context_usage"}),
                        Default::default(),
                        std::sync::Arc::new(|_| {}),
                    )
                    .await
                    .unwrap();
                let usage = &budget.details["context"];
                assert_eq!(usage["sessionId"], harness.session_id(), "{usage}");
                assert_eq!(usage["inventory"],serde_json::json!({"sources":["fixture.memory"],"transformers":1,"compactionHandlers":1}));
                assert_eq!(usage["tokens"], 0);
                assert!(usage["window"].as_u64().unwrap() > 0);
                assert_eq!(
                    usage["threshold"].as_i64().unwrap(),
                    usage["window"].as_i64().unwrap() - usage["reserveTokens"].as_i64().unwrap()
                );
                invoke(&echo, "batch").await.unwrap();
                let registered = wait_for_live(&harness, "live_echo", true).await.unwrap();
                assert!(
                    registered.live_registration_source().is_some(),
                    "batch registrations carry the same source proof as individual registrations"
                );
                let snapshot = harness.tool_registry_snapshot().unwrap();
                assert_eq!(snapshot.effective, ["echo", "live_echo", "live_peer"]);
                assert_eq!(
                    harness.lane("main").get_active_tools().await.unwrap(),
                    ["echo", "live_echo", "live_peer"]
                );
                let catalog = snapshot.catalog(true, false);
                assert_eq!(catalog.as_array().unwrap().len(), 2);
                assert_eq!(catalog[1]["defaultActive"], false);
                // --tools explicitly opts the peer in without changing its default.
                assert_eq!(catalog[1]["active"], true);
                assert_eq!(catalog[0]["executionMode"], "sequential");
                assert_eq!(catalog[1]["executionMode"], "parallel");
                assert_eq!(registered.execution_mode(), rpi_agent::ToolExecutionMode::Sequential);
                assert_eq!(snapshot.loadout.prompt_guidelines("live_echo"), ["Use live echo carefully"]);
                assert!(catalog[1].get("parameters").is_none());
                let live_prompt = harness.get_system_prompt().await.unwrap().unwrap();
                assert!(live_prompt.contains("Echo a live value"));
                assert_eq!(live_prompt.matches("Use live echo carefully").count(), 1);
                assert!(live_prompt.contains("Opt-in peer"));
                harness.lane("main").set_active_tools(vec!["echo".into(), "live_echo".into()]).await.unwrap();
                let filtered = harness.tool_registry_snapshot().unwrap();
                assert_eq!(filtered.effective, ["echo", "live_echo"]);
                assert_eq!(filtered.catalog(true, false)[1]["active"], false);
                assert!(!harness.get_system_prompt().await.unwrap().unwrap().contains("Opt-in peer"));
                harness
                    .lane("main")
                    .set_active_tools(vec!["live_peer".into()])
                    .await
                    .unwrap();
                let live_prompt = harness.get_system_prompt().await.unwrap().unwrap();
                assert!(live_prompt.contains("Opt-in peer"));
                assert!(!live_prompt.contains("Echo a live value"));
                harness
                    .lane("main")
                    .set_active_tools(vec!["echo".into()])
                    .await
                    .unwrap();
                invoke(&echo, "clear_batch").await.unwrap();
                wait_for_live(&harness, "live_echo", false).await;
                assert_eq!(harness.get_system_prompt().await.unwrap().unwrap(), prompt);
                assert!(invoke(&registered, "echo")
                    .await
                    .unwrap_err()
                    .contains("no longer registered"));
                harness.lane("main").set_active_tools(vec![]).await.unwrap();
                // Exercise the SDK through the real library after registration.
                invoke(&echo, "register").await.unwrap();
                let live = wait_for_live(&harness, "live_echo", true).await.unwrap();
                assert!(harness
                    .lane("main")
                    .get_active_tools()
                    .await
                    .unwrap()
                    .is_empty());
                assert_eq!(
                    harness.tool_registry_snapshot().unwrap().effective,
                    ["echo", "live_echo"]
                );
                let owner = live.live_registration_owner().expect("live tool owner");
                harness
                    .lane("main")
                    .set_active_tools(vec!["live_echo".into()])
                    .await
                    .unwrap();
                // The single registration has no prompt metadata. Selecting only
                // live_echo must also remove the inactive static echo's hints.
                let live_only = harness.get_system_prompt().await.unwrap().unwrap();
                assert!(!live_only.contains(snippet));
                assert!(!live_only.contains(rule));
                assert!(!live_only.contains("Echo a live value"));
                assert!(!live_only.contains("Use live echo carefully"));
                // Two tools share one Rust callback and receive identical arguments.
                invoke(&echo, "register_peer").await.unwrap();
                let peer = wait_for_live(&harness, "live_peer", true).await.unwrap();
                let (original, other) = tokio::join!(probe_identity(&live), probe_identity(&peer));
                assert_ne!(original, other);
                assert_eq!(probe_identity(&echo).await, None);
                assert_eq!(harness.get_system_prompt().await.unwrap().unwrap(), live_only);
                invoke(&echo, "reject_update").await.unwrap();
                assert_eq!(probe_identity(&live).await, original);
                invoke(&echo, "update").await.unwrap();
                assert!(invoke(&live, "echo")
                    .await
                    .unwrap_err()
                    .contains("no longer registered"));
                let updated = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let current = wait_for_live(&harness, "live_echo", true).await.unwrap();
                        if current.schema().description == "Updated echo" {
                            break current;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(
                    updated.schema().parameters.as_value()["properties"]["text"]["maxLength"],
                    32
                );
                assert_ne!(probe_identity(&updated).await, original);
                assert_eq!(
                    harness.tool_registry_snapshot().unwrap().effective,
                    ["live_echo"]
                );
                invoke(&echo, "unregister").await.unwrap();
                wait_for_live(&harness, "live_echo", false).await;
                invoke(&echo, "register").await.unwrap();
                let next = wait_for_live(&harness, "live_echo", true).await.unwrap();
                assert!(invoke(&live, "echo")
                    .await
                    .unwrap_err()
                    .contains("no longer registered"));
                assert_eq!(next.live_registration_owner(), Some(owner));
                assert_eq!(
                    harness.tool_registry_snapshot().unwrap().effective,
                    ["live_echo"]
                );
                let replacement = probe_identity(&next).await;
                assert_ne!(replacement, original);
                assert_eq!(probe_identity(&peer).await, other);

                // An explicit mixed selection can re-pin only the same library.
                harness
                    .lane("main")
                    .set_active_tools(vec!["echo".into(), "live_echo".into()])
                    .await
                    .unwrap();
                Some((next, owner, replacement))
            } else {
                None
            };
            drop(tools);

            // Rebuild from the current extension snapshot, not cached prompt metadata.
            let outcome = if previous.is_some() {
                reload_extension_resources_preserving(&harness, &context, &[]).await
            } else {
                reload_extension_resources(&harness, &context).await
            };
            assert!(!outcome.had_errors, "{}", outcome.summary);
            if let Some((ref next, owner, replacement)) = previous {
                wait_for_live(&harness, "live_echo", false).await;
                assert!(invoke(next, "echo")
                    .await
                    .unwrap_err()
                    .contains("no longer registered"));
                let fresh = harness
                    .get_tools()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|tool| tool.tool.schema().name == "echo")
                    .unwrap();
                invoke(&fresh.tool, "register").await.unwrap();
                let fresh_live = wait_for_live(&harness, "live_echo", true).await.unwrap();
                assert_ne!(fresh_live.live_registration_owner().unwrap(), owner);
                assert_ne!(probe_identity(&fresh_live).await, replacement);
                assert_eq!(
                    harness.tool_registry_snapshot().unwrap().effective,
                    ["echo", "live_echo"]
                );
                invoke(&fresh_live, "echo").await.unwrap();
                harness.lane("main").set_active_tools(vec![]).await.unwrap();
            }
            let prompt = harness.get_system_prompt().await.unwrap().unwrap();
            assert!(prompt.contains(snippet));
            assert_eq!(prompt.matches(rule).count(), 1);

            // A loaded tool's contributions disappear when it is inactive.
            context.args.tools = Some(vec!["read".into()]);
            reload_extension_resources(&harness, &context).await;
            let prompt = harness.get_system_prompt().await.unwrap().unwrap();
            assert!(!prompt.contains(snippet));
            assert!(!prompt.contains(rule));
            assert!(prompt.contains("- read  — Read file contents"));

            // An explicit denylist suppresses the same contributions.
            context.args.tools = Some(vec!["echo".into()]);
            context.args.exclude_tools = Some(vec!["echo".into()]);
            reload_extension_resources(&harness, &context).await;
            let prompt = harness.get_system_prompt().await.unwrap().unwrap();
            assert!(!prompt.contains(snippet));
            assert!(!prompt.contains(rule));
            assert!(!harness
                .get_tools()
                .await
                .unwrap()
                .iter()
                .any(|tool| tool.tool.schema().name == "echo"));

            // Re-enabling brings the contributions back, without duplication.
            context.args.exclude_tools = None;
            context.args.tools = Some(vec!["echo".into()]);
            reload_extension_resources(&harness, &context).await;
            let prompt = harness.get_system_prompt().await.unwrap().unwrap();
            assert!(prompt.contains(snippet));
            assert_eq!(prompt.matches(rule).count(), 1);

            // An explicit system prompt remains an exact replacement.
            context.args.tools = Some(vec!["echo".into(), "live_echo".into()]);
            context.args.system_prompt = Some("CUSTOM PROMPT".into());
            reload_extension_resources(&harness, &context).await;
            if live_fixture {
                let echo = wait_for_live(&harness, "echo", true).await.unwrap();
                invoke(&echo, "batch").await.unwrap();
                wait_for_live(&harness, "live_echo", true).await.unwrap();
                assert_eq!(
                    harness
                        .tool_registry_snapshot()
                        .unwrap()
                        .catalog(true, false)
                        .as_array()
                        .unwrap()
                        .len(),
                    1
                );
            }
            assert_eq!(
                harness.get_system_prompt().await.unwrap().as_deref(),
                Some("CUSTOM PROMPT")
            );

            // Unloading a tool must not leave prompt metadata behind.
            context.args.system_prompt = None;
            context.args.extension.clear();
            reload_extension_resources(&harness, &context).await;
            let prompt = harness.get_system_prompt().await.unwrap().unwrap();
            assert!(!prompt.contains(snippet));
            assert!(!prompt.contains(rule));
        });
}

async fn probe_identity(tool: &std::sync::Arc<dyn rpi_agent::AgentTool>) -> Option<i64> {
    let result = tool
        .execute(
            "same-call-id",
            serde_json::json!({"text":"hi", "liveFixture":"probe",
            "__rpi":{"toolName":"forged", "liveToolToken":-1}}),
            Default::default(),
            std::sync::Arc::new(|_| {}),
        )
        .await
        .unwrap();
    let ctx = &result.details["context"];
    if tool.live_registration_owner().is_none() {
        assert!(ctx["toolName"].is_null() && ctx["liveToolToken"].is_null());
        return None;
    }
    assert_eq!(ctx["toolName"], tool.schema().name);
    assert_eq!(ctx["route"], tool.schema().name);
    let token = ctx["liveToolToken"].as_i64().unwrap();
    assert!(token > 0);
    Some(token)
}

async fn invoke(tool: &std::sync::Arc<dyn rpi_agent::AgentTool>, op: &str) -> Result<(), String> {
    tool.execute(
        op,
        serde_json::json!({"text":"hi", "liveFixture":op}),
        Default::default(),
        std::sync::Arc::new(|_| {}),
    )
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

async fn wait_for_live(
    harness: &rpi_harness::agent_harness::AgentHarness,
    name: &str,
    present: bool,
) -> Option<std::sync::Arc<dyn rpi_agent::AgentTool>> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let live = harness
                .get_tools()
                .await
                .unwrap()
                .into_iter()
                .find(|tool| tool.tool.schema().name == name);
            if live.is_some() == present {
                return live.map(|tool| tool.tool);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("live registry did not converge")
}
