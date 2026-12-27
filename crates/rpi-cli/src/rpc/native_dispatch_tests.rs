//! Production dispatcher fixtures: real JSONL reader/writer, harness and tools.
use super::tests::{rpc_test_harness, start_test_rpc};
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use rpi_ai::providers::faux::{faux_assistant_message, FauxProvider, FauxScript, FauxStep};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

async fn send(client: &mut tokio::io::DuplexStream, value: Value) {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    client.write_all(&bytes).await.unwrap();
}
fn png_block() -> Value {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[4, 8, 16, 255])
            .unwrap();
    }
    json!({"type":"image", "mimeType":"image/png", "data":STANDARD.encode(bytes)})
}
async fn stop(client: &mut tokio::io::DuplexStream, task: tokio::task::JoinHandle<i32>) {
    send(client, json!({"type":"stop","id":"stop"})).await;
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn bounded_display_history_keeps_the_cursor_past_oversized_rows() {
    let (harness, _) = rpc_test_harness("unused", 0.0).await;
    let mut ids = Vec::new();
    for size in [265, 1_000, 165] {
        ids.push(
            harness
                .append_message(rpi_ai::UserMessage::new("x".repeat(size), 0).into())
                .await
                .unwrap(),
        );
    }
    let budget = 620;
    let newest =
        crate::rpc::message_queries::display_page(&harness, &json!({}), None, Some(budget))
            .await
            .unwrap();
    assert!(serde_json::to_vec(&newest).unwrap().len() <= budget);
    assert_eq!(newest["hasMore"], true);
    assert_eq!(newest["messages"].as_array().unwrap().len(), 2);
    assert_eq!(newest["messages"][0]["entryId"], ids[1]);
    assert_eq!(newest["messages"][0]["role"], "entry");
    assert_eq!(newest["messages"][1]["entryId"], ids[2]);
    let older = crate::rpc::message_queries::display_page(
        &harness,
        &json!({"beforeId": newest["firstId"]}),
        None,
        Some(budget),
    )
    .await
    .unwrap();
    assert_eq!(older["messages"].as_array().unwrap().len(), 1);
    assert_eq!(older["messages"][0]["entryId"], ids[0]);
    assert_eq!(older["hasMore"], false);
}

#[tokio::test]
async fn child_observation_commands_require_an_active_host() {
    let (harness, _) = rpc_test_harness("unused", 0.0).await;
    let parent = harness.session().storage().metadata().id;
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    let ready = output.wait_for(|frame| frame["type"] == "ready").await;
    assert!(ready.get("childAgents").is_none());
    assert!(!ready["supportedCommands"]
        .as_array()
        .unwrap()
        .contains(&json!("get_child_agents")));
    send(
        &mut client,
        json!({"type":"get_child_agents","id":"children","version":1,"parentSessionId":parent}),
    )
    .await;
    assert_eq!(
        output.wait_for(|frame| frame["id"] == "children").await["success"],
        false
    );
    stop(&mut client, task).await;
}

/// Production dispatcher probe for the read-only provenance read: the frozen
/// `AgentHarnessResources.context_files` list is what the host actually used
/// to compose the system prompt, so the RPC must return it verbatim and in
/// load order, with no invented role classification.
#[tokio::test]
async fn context_files_rpc_returns_the_frozen_prompt_provenance() {
    let (harness, _) = rpc_test_harness("unused", 0.0).await;
    let files = vec![
        "/home/user/.rpi/SYSTEM.md".to_string(),
        "/work/proj/.rpi/APPEND_SYSTEM.md".to_string(),
        "/home/user/.rpi/AGENTS.md".to_string(),
        "/work/proj/AGENTS.md".to_string(),
    ];
    harness
        .set_resources(rpi_harness::types::AgentHarnessResources {
            context_files: files.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    // `AgentHarness` shares its inner state, so the dispatcher observes the
    // same frozen provenance this handle mutates below.
    let (mut client, output, task) =
        start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
    let ready = output.wait_for(|frame| frame["type"] == "ready").await;
    assert!(ready["supportedCommands"]
        .as_array()
        .unwrap()
        .contains(&json!("get_context_files")));
    assert_eq!(ready["contextFiles"]["command"], "get_context_files");
    assert_eq!(ready["contextFiles"]["version"], 1);

    send(
        &mut client,
        json!({"type":"get_context_files","id":"files"}),
    )
    .await;
    let reply = output.wait_for(|frame| frame["id"] == "files").await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(
        reply["data"],
        json!({
            "version": 1,
            "files": [
                {"path": files[0], "order": 0},
                {"path": files[1], "order": 1},
                {"path": files[2], "order": 2},
                {"path": files[3], "order": 3},
            ]
        })
    );
    // No prompt text leaks through the provenance read.
    assert!(reply.to_string().find("unused").is_none());

    // An empty provenance (e.g. `--no-context-files` with the default prompt)
    // is a successful empty list, not an error.
    harness
        .set_resources(rpi_harness::types::AgentHarnessResources::default())
        .await
        .unwrap();
    send(
        &mut client,
        json!({"type":"get_context_files","id":"empty"}),
    )
    .await;
    let empty = output.wait_for(|frame| frame["id"] == "empty").await;
    assert_eq!(empty["data"], json!({"version": 1, "files": []}));
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_observation_rpc_binds_cursors_and_cancels_only_one_sibling() {
    use rpi_extensions::RuntimeActionHost;

    let provider = FauxProvider::new(
        FauxScript::new()
            .with_text("slow A")
            .with_text("slow B")
            .with_tokens_per_second(0.1),
    );
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    let parent = harness.session().storage().metadata().id;
    let (host, cell) = crate::extensions_actions::HarnessActionHost::new_empty(
        vec![],
        std::env::temp_dir(),
        tokio::runtime::Handle::current(),
        Default::default(),
        rpi_extensions::ToolCallContext::default(),
    );
    crate::extensions_actions::HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
    let host = Arc::new(host);
    let bridge = rpi_extensions::ActionBridge::new(tokio::runtime::Handle::current(), host.clone());
    let extensions = rpi_extensions::ExtensionSession::from_parts(
        Arc::new(rpi_extensions::ExtensionRegistry::new().snapshot()),
        rpi_extensions::PluginKeepalive::empty(),
        Vec::new(),
        Some(bridge),
    );
    let (mut client, output, task) = super::tests::start_test_rpc_with_lifecycle(
        harness.clone(),
        rpi_extensions::UiDialogMailbox::new(),
        Some(Arc::new(Mutex::new(extensions))),
    );
    let ready = output.wait_for(|frame| frame["type"] == "ready").await;
    assert_eq!(
        ready["childAgents"],
        crate::extensions_actions::child_observation_capabilities()
    );

    let args = json!({"op":"start", "input":"example task", "maxTurns":1,"timeoutSeconds":30});
    let first = host
        .independent_run_for_tool(42, args.clone(), Some("tool-a".into()))
        .await
        .unwrap()["runId"]
        .clone();
    let second = host
        .independent_run_for_tool(42, args, Some("tool-b".into()))
        .await
        .unwrap()["runId"]
        .clone();
    send(
        &mut client,
        json!({"type":"get_child_agents","id":"list","version":1,"parentSessionId":parent}),
    )
    .await;
    let list = output.wait_for(|frame| frame["id"] == "list").await;
    let rows = list["data"]["children"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{list}");
    assert!(rows
        .iter()
        .any(|row| row["childId"] == first && row["parentToolCallId"] == "tool-a"));
    let epoch = list["data"]["epoch"].clone();

    for (request, scope, requested_epoch) in [
        ("wrong-parent", json!("elsewhere"), epoch.clone()),
        ("stale-epoch", json!(parent), json!("old-epoch")),
    ] {
        send(&mut client, json!({"type":"cancel_child_agent","id":request,"version":1,"parentSessionId":scope,"epoch":requested_epoch,"childId":first})).await;
        assert_eq!(
            output.wait_for(|frame| frame["id"] == request).await["success"],
            false
        );
    }
    send(&mut client, json!({"type":"cancel_child_agent","id":"cancel","version":1,"parentSessionId":parent,"epoch":epoch,"childId":first})).await;
    assert_eq!(
        output.wait_for(|frame| frame["id"] == "cancel").await["data"]["status"],
        "cancelled"
    );
    assert_eq!(
        host.independent_run(42, json!({"op":"poll","runId":second}))
            .await
            .unwrap()["status"],
        "running"
    );
    host.independent_run(42, json!({"op":"dispose","runId":first}))
        .await
        .unwrap();

    send(&mut client, json!({"type":"get_child_agent_events","id":"events","version":1,"parentSessionId":parent,"epoch":epoch,"childId":first,"afterSeq":0,"limit":32})).await;
    let page = output.wait_for(|frame| frame["id"] == "events").await;
    assert!(
        page["data"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["event"]["type"] == "child_status"
                && event["event"]["status"] == "failed"),
        "{page}"
    );
    host.independent_run(42, json!({"op":"dispose","runId":second}))
        .await
        .unwrap();
    stop(&mut client, task).await;
}

#[tokio::test]
async fn production_stop_run_fences_compaction_before_admission() {
    use rpi_harness::session::types::RecordQuery;

    let (harness, provider) = rpc_test_harness("unused", 0.0).await;
    let retained = harness.clone();
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    let ready = output.wait_for(|m| m["type"] == "ready").await;
    assert!(ready["supportedCommands"]
        .as_array()
        .unwrap()
        .contains(&json!("stop_run")));

    // Both commands arrive in one read on the single-threaded task executor.
    // The accepted compaction has not acquired a harness lease yet.
    client
        .write_all(
            b"{\"type\":\"compact\",\"id\":\"compact\"}\n{\"type\":\"stop_run\",\"id\":\"stop-run\"}\n",
        )
        .await
        .unwrap();
    let reply = output.wait_for(|m| m["id"] == "stop-run").await;
    assert_eq!(reply["success"], true);
    assert_eq!(reply["data"]["stopped"], true);
    let settled = output
        .wait_for(|m| m["type"] == "agent_settled" && m["requestId"] == "compact")
        .await;
    assert_eq!(settled["outcome"], "aborted");
    assert!(settled["runId"].is_null());
    assert!(retained
        .session()
        .find_records(&RecordQuery {
            record_type: Some("operation_started".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        provider
            .state()
            .call_count
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_progress_is_paired_and_precedes_settlement() {
    for (fails, correlated) in [(false, true), (true, true), (false, false), (true, false)] {
        let script = FauxScript::new();
        let mut summary = faux_assistant_message("## Goal\nSummary", rpi_ai::StopReason::Stop);
        if fails {
            summary.stop_reason = rpi_ai::StopReason::Error;
            summary.error_message = Some("summary failed".into());
        }
        script.set_responses(vec![FauxStep::message(summary)]);
        let provider = FauxProvider::new(script);
        let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            compaction: rpi_harness::types::CompactionSettings {
                enabled: false,
                reserve_tokens: 100,
                keep_recent_tokens: 20,
            },
            ..Default::default()
        })
        .await
        .unwrap();
        for n in 0..12 {
            harness
                .append_message(
                    rpi_ai::UserMessage::new(format!("turn {n}: {}", "words ".repeat(40)), n)
                        .into(),
                )
                .await
                .unwrap();
        }
        let (mut client, output, task) = super::tests::start_test_rpc_with_execution(
            harness,
            rpi_extensions::UiDialogMailbox::new(),
            None,
            correlated,
        );
        send(&mut client, json!({"type":"compact", "id":"compact"})).await;
        let settled = output.wait_for(|m| m["type"] == "agent_settled").await;
        assert_eq!(
            settled["outcome"],
            if fails { "failed" } else { "compacted" },
            "{settled}"
        );
        let messages = output.messages();
        let progress: Vec<_> = messages
            .iter()
            .filter(|m| m["type"] == "compaction_progress")
            .collect();
        assert_eq!(progress.len(), 2, "{messages:?}");
        for (event, active) in progress.iter().zip([true, false]) {
            assert_eq!(event["active"], active);
            assert_eq!(event["manual"], true);
            assert_eq!(event["lane"], "main");
            assert_eq!(event["runId"], settled["runId"]);
            if correlated {
                assert_eq!(event["requestId"], "compact");
                assert!(event["executionId"].is_string());
            } else {
                assert!(event.get("requestId").is_none());
                assert!(event.get("executionId").is_none());
            }
        }
        let position = |kind: &str| messages.iter().rposition(|m| m["type"] == kind);
        assert!(position("compaction_progress") < position("agent_settled"));
        if correlated {
            assert!(position("compaction_progress") < position("execution_released"));
        }
        stop(&mut client, task).await;
    }
}

async fn pending_read_harness(turns: usize) -> (AgentHarness, Arc<FauxProvider>) {
    let router = Arc::new(rpi_tools::file_io::FileIORouter::new());
    let env = Arc::new(rpi_tools::InMemoryExecutionEnv::new());
    let context =
        rpi_tools::ExecutionToolContext::new(env.clone(), Some(env)).with_file_io(router.clone());
    let mut script = FauxScript::new();
    for _ in 0..turns {
        script = script.with_tool_call("read", json!({"path":"/workspace/pending.txt"}));
    }
    let provider = FauxProvider::new(script);
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider.clone()],
        tools: vec![rpi_harness::types::HarnessTool::new(
            rpi_tools::create_read_tool(&context, None),
        )],
        ..Default::default()
    })
    .await
    .unwrap();
    crate::session::register_file_io_router(&harness, &router);
    (harness, provider)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_stop_run_preserves_queue_during_tool_execution() {
    let (harness, provider) = pending_read_harness(1).await;
    let retained = harness.clone();
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    send(
        &mut client,
        json!({"type":"configure_file_io","id":"config","readText":true,"writeText":false}),
    )
    .await;
    assert_eq!(
        output.wait_for(|m| m["id"] == "config").await["success"],
        true
    );
    send(
        &mut client,
        json!({"type":"prompt","id":"run","message":"read"}),
    )
    .await;
    let request = output.wait_for(|m| m["type"] == "file_io_request").await;
    for queue in ["steer", "followUp"] {
        send(
            &mut client,
            json!({"type":"queue_message","id":queue,"message":queue,"deliverAs":queue}),
        )
        .await;
        assert_eq!(output.wait_for(|m| m["id"] == queue).await["success"], true);
    }

    send(&mut client, json!({"type":"stop_run","id":"stop-run"})).await;
    let reply = output.wait_for(|m| m["id"] == "stop-run").await;
    assert_eq!(reply["success"], true);
    assert_eq!(reply["data"]["stopped"], true);
    output
        .wait_for(|m| {
            m["type"] == "file_io_request_closed" && m["requestId"] == request["requestId"]
        })
        .await;
    let settled = output
        .wait_for(|m| m["type"] == "agent_settled" && m["requestId"] == "run")
        .await;
    assert_eq!(settled["outcome"], "aborted");
    assert!(settled["reclaimed"].is_null());
    let pending = retained.queued_messages().await.unwrap();
    assert_eq!(pending.steering.len(), 1);
    assert_eq!(pending.steering[0].text, "steer");
    assert_eq!(pending.follow_up.len(), 1);
    assert_eq!(pending.follow_up[0].text, "followUp");
    assert_eq!(
        provider
            .state()
            .call_count
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_legacy_client_gets_no_autonomous_settlement_or_execution_frames() {
    let provider = FauxProvider::new(FauxScript::new().with_text("autonomous").with_text("rpc"));
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    let retained = harness.clone();
    let (mut client, output, task) = super::tests::start_test_rpc_with_execution(
        harness,
        rpi_extensions::UiDialogMailbox::new(),
        None,
        false,
    );
    let ready = output.wait_for(|m| m["type"] == "ready").await;
    assert!(ready["semantics"]["executionLifecycle"].is_null());
    assert_eq!(
        ready["semantics"]["executionLifecycleOptIn"]["value"],
        "correlated-v1"
    );
    retained
        .lane("main")
        .send_message(
            rpi_ai::UserMessage::new("plugin kickoff", 0).into(),
            rpi_harness::types::SendMessageOptions {
                trigger_turn: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    output.wait_for(|m| m["type"] == "agent_end").await;
    // A normal RPC command still settles exactly once in legacy mode.
    send(
        &mut client,
        json!({"type":"prompt", "id":"legacy", "message":"next"}),
    )
    .await;
    let settled = output
        .wait_for(|m| m["type"] == "agent_settled" && m["requestId"] == "legacy")
        .await;
    assert_eq!(settled["outcome"], "completed");
    stop(&mut client, task).await;
    let messages = output.messages();
    assert!(!messages
        .iter()
        .any(|m| m["type"] == "execution_started" || m["type"] == "execution_released"));
    assert_eq!(
        messages
            .iter()
            .filter(|m| m["type"] == "agent_settled")
            .count(),
        1
    );
    assert!(messages
        .iter()
        .filter(|m| m["type"] == "agent_start")
        .all(|m| m.get("executionId").is_none()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_plugin_execution_settles_without_an_rpc_prompt() {
    let (harness, _) = rpc_test_harness("autonomous", 0.0).await;
    let retained = harness.clone();
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    output.wait_for(|m| m["type"] == "ready").await;
    let result = retained
        .lane("main")
        .send_message(
            rpi_ai::UserMessage::new("plugin kickoff", 0).into(),
            rpi_harness::types::SendMessageOptions {
                trigger_turn: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let rpi_harness::agent_harness::SendMessageResult::Run(run) = result else {
        panic!("plugin must start a run");
    };
    let settled = output.wait_for(|m| m["type"] == "agent_settled").await;
    assert_eq!(settled["runId"], run.run_id);
    assert_eq!(settled["outcome"], "completed");
    assert!(settled["executionId"].is_string());
    assert!(settled["requestId"].is_null());
    stop(&mut client, task).await;
    let messages = output.messages();
    let lifecycle: Vec<_> = messages
        .iter()
        .filter(|event| event["executionId"] == settled["executionId"])
        .filter_map(|event| match event["type"].as_str() {
            Some(kind @ ("execution_started" | "execution_released" | "agent_settled")) => {
                Some(kind)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        lifecycle,
        ["execution_started", "execution_released", "agent_settled"]
    );
    let started = messages
        .iter()
        .find(|event| event["type"] == "execution_started")
        .unwrap();
    assert!(
        started["runId"].is_null(),
        "durable identity is not known at admission"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_terminal_publication_releases_admission_before_next_prompt() {
    use crate::rpc::prompt_content::validation_test_hook::{Gate, ReleaseOnDrop};
    use std::sync::atomic::Ordering;

    let provider = FauxProvider::new(FauxScript::new().with_text("first").with_text("second"));
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider.clone()],
        ..Default::default()
    })
    .await
    .unwrap();
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    let mut previous_run = Value::Null;
    // Rejection and settlement are both terminal boundaries. A client may send
    // its next request as soon as either arrives, with no sleep or busy retry.
    for (id, invalid) in [
        ("terminal-invalid", true),
        ("terminal-first", false),
        ("terminal-second", false),
    ] {
        let gate = Gate::register(id);
        let _release = ReleaseOnDrop(gate.clone());
        gate.release();
        let request = if invalid {
            json!({"type":"prompt","id":id,"contentBlocks":[{
                "type":"image","mimeType":"image/png","data":"AAAA"
            }]})
        } else {
            json!({"type":"prompt","id":id,"message":"next run","returnRunId":id=="terminal-second"})
        };
        send(&mut client, request).await;
        let response = output.wait_for(|m| m["id"] == id).await;
        assert_eq!(response["success"], !invalid, "{response}");
        if !invalid {
            let settled = output
                .wait_for(|m| m["type"] == "agent_settled" && m["runId"] != previous_run)
                .await;
            assert_eq!(settled["outcome"], "completed", "{settled}");
            if id == "terminal-second" {
                assert_eq!(response["data"]["runId"], settled["runId"]);
            } else {
                assert!(response["data"].get("runId").is_none());
            }
            previous_run = settled["runId"].clone();
            assert!(previous_run.is_string());
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            gate.terminal_observed.cancelled(),
        )
        .await
        .unwrap();
        assert!(
            !gate.terminal_active.load(Ordering::Acquire),
            "terminal publication for {id} must expose idle admission"
        );
    }
    assert_eq!(provider.state().call_count.load(Ordering::SeqCst), 2);
    let messages = output.messages();
    let first = messages
        .iter()
        .position(|m| m["type"] == "agent_settled")
        .unwrap();
    let next = messages
        .iter()
        .position(|m| m["id"] == "terminal-second")
        .unwrap();
    assert!(first < next, "successor acceptance must follow settlement");
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_prompt_pixels_and_model_are_checked_before_acceptance_or_persistence() {
    let mut model = FauxProvider::new(FauxScript::new()).default_model().clone();
    model.input = vec![rpi_ai::types::InputModality::Text];
    let provider =
        FauxProvider::with_models(FauxScript::new().with_text("unused"), vec![model.clone()]);
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model,
        models: vec![provider.clone()],
        ..Default::default()
    })
    .await
    .unwrap();
    let retained = harness.clone();
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    for (id, image, expected) in [
        (
            1,
            json!({"type":"image","mimeType":"image/png","data":"AAAA"}),
            "contentBlocks[0]",
        ),
        (2, png_block(), "does not support image"),
    ] {
        send(
            &mut client,
            json!({"type":"prompt","id":id,"contentBlocks":[image]}),
        )
        .await;
        let response = output.wait_for(|m| m["id"] == id).await;
        assert_eq!(response["success"], false);
        assert!(
            response["error"].as_str().unwrap().contains(expected),
            "{response}"
        );
    }
    assert_eq!(
        provider
            .state()
            .call_count
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(retained
        .session()
        .storage()
        .find_entries(&EntryQuery::default())
        .await
        .unwrap()
        .is_empty());
    assert!(!output
        .messages()
        .iter()
        .any(|m| m["type"] == "agent_settled"));
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_ordered_blocks_reach_model_and_native_history_unchanged() {
    let blocks = vec![
        png_block(),
        json!({"type":"text","text":"middle"}),
        png_block(),
    ];
    let expected: Vec<Content> = blocks
        .iter()
        .cloned()
        .map(|b| serde_json::from_value(b).unwrap())
        .collect();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let seen = captured.clone();
    let script = FauxScript::new();
    script.set_responses(vec![FauxStep::factory(move |ctx| {
        *seen.lock().unwrap() = ctx.messages.clone();
        faux_assistant_message("done", StopReason::Stop)
    })]);
    let mut model = FauxProvider::new(FauxScript::new()).default_model().clone();
    model.input.push(rpi_ai::types::InputModality::Image);
    let provider = FauxProvider::with_models(script, vec![model.clone()]);
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model,
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    send(
        &mut client,
        json!({"type":"prompt","id":1,"contentBlocks":blocks}),
    )
    .await;
    assert_eq!(
        output.wait_for(|m| m["id"] == 1).await["data"]["accepted"],
        true
    );
    output.wait_for(|m| m["type"] == "agent_settled").await;
    let messages = captured.lock().unwrap().clone();
    assert!(messages
        .iter()
        .any(|m| matches!(m, rpi_ai::types::Message::User(u)
        if u.content == rpi_ai::types::UserContent::Blocks(expected.clone()))));
    send(&mut client, json!({"type":"get_messages","id":2})).await;
    let history = output.wait_for(|m| m["id"] == 2).await;
    assert!(history.to_string().contains("middle"));
    assert!(history
        .to_string()
        .contains(blocks[0]["data"].as_str().unwrap()));
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_prompt_alias_precedence_and_bad_block_shape_never_fall_back() {
    let (harness, provider) = rpc_test_harness("done", 0.0).await;
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    for (id, payload) in [
        (1, json!({"message":null,"content":"fallback"})),
        (2, json!({"message":"fallback","contentBlocks":null})),
        (3, json!({"contentBlocks":[{"type":"text","text":42}]})),
    ] {
        let mut command = payload;
        command["type"] = json!("prompt");
        command["id"] = json!(id);
        send(&mut client, command).await;
        assert_eq!(output.wait_for(|m| m["id"] == id).await["success"], false);
    }
    assert_eq!(
        provider
            .state()
            .call_count
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    send(
        &mut client,
        json!({"type":"prompt","id":4,"message":"first","content":"second","prompt":"third"}),
    )
    .await;
    assert_eq!(output.wait_for(|m| m["id"] == 4).await["success"], true);
    output.wait_for(|m| m["type"] == "agent_settled").await;
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_file_io_dispatch_reads_unsaved_client_text_and_rejects_active_configuration() {
    let router = Arc::new(rpi_tools::file_io::FileIORouter::new());
    let env = Arc::new(rpi_tools::InMemoryExecutionEnv::new());
    let context =
        rpi_tools::ExecutionToolContext::new(env.clone(), Some(env)).with_file_io(router.clone());
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call("read", json!({"path":"/workspace/unsaved.txt"}))
            .with_text("done"),
    );
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![rpi_harness::types::HarnessTool::new(
            rpi_tools::create_read_tool(&context, None),
        )],
        ..Default::default()
    })
    .await
    .unwrap();
    crate::session::register_file_io_router(&harness, &router);
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    let ready = output.wait_for(|m| m["type"] == "ready").await;
    assert_eq!(ready["fileIO"], crate::rpc::file_io::capabilities());
    assert_eq!(
        ready["promptContent"],
        crate::rpc::prompt_content::prompt_capabilities()
    );
    assert_eq!(ready["semantics"]["messageIds"], "sessionEntryId-v1");
    assert_eq!(ready["semantics"]["promptRequireActive"], "v1");
    send(
        &mut client,
        json!({"type":"configure_file_io","id":1,"readText":true,"writeText":false}),
    )
    .await;
    assert_eq!(output.wait_for(|m| m["id"] == 1).await["success"], true);
    send(
        &mut client,
        json!({"type":"prompt","id":2,"message":"read unsaved buffer"}),
    )
    .await;
    let request = output.wait_for(|m| m["type"] == "file_io_request").await;
    assert_eq!(request["path"], "/workspace/unsaved.txt");
    send(
        &mut client,
        json!({"type":"configure_file_io","id":3,"readText":false,"writeText":false}),
    )
    .await;
    assert_eq!(output.wait_for(|m| m["id"] == 3).await["success"], false);
    send(
        &mut client,
        json!({"type":"set_model","id":4,"modelId":"other"}),
    )
    .await;
    assert!(output.wait_for(|m| m["id"] == 4).await["error"]
        .as_str()
        .unwrap()
        .contains("active"));
    send(&mut client, json!({"type":"file_io_response","id":"read-reply","requestId":request["requestId"],"result":{"content":"unsaved client buffer\n"}})).await;
    let reply = output.wait_for(|m| m["id"] == "read-reply").await;
    assert_eq!(reply["command"], "file_io_response");
    assert_eq!(reply["data"]["accepted"], true);
    output
        .wait_for(|m| {
            m["type"] == "file_io_request_closed" && m["requestId"] == request["requestId"]
        })
        .await;
    output.wait_for(|m| m["type"] == "agent_settled").await;
    send(&mut client, json!({"type":"get_messages","id":5})).await;
    assert!(output
        .wait_for(|m| m["id"] == 5)
        .await
        .to_string()
        .contains("unsaved client buffer"));
    send(
        &mut client,
        json!({"type":"configure_file_io","id":6,"readText":false,"writeText":false}),
    )
    .await;
    assert_eq!(output.wait_for(|m| m["id"] == 6).await["success"], true);
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_file_io_write_and_edit_use_the_same_client_backend() {
    let router = Arc::new(rpi_tools::file_io::FileIORouter::new());
    let env = Arc::new(rpi_tools::InMemoryExecutionEnv::new());
    let context =
        rpi_tools::ExecutionToolContext::new(env.clone(), Some(env)).with_file_io(router.clone());
    let provider = FauxProvider::new(FauxScript::new()
        .with_tool_call("write", json!({"path":"/workspace/buffer.txt","content":"original"}))
        .with_tool_call("edit", json!({"path":"/workspace/buffer.txt","edits":[{"oldText":"original","newText":"edited"}]}))
        .with_text("done"));
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![
            rpi_harness::types::HarnessTool::new(rpi_tools::create_write_tool(&context)),
            rpi_harness::types::HarnessTool::new(rpi_tools::create_edit_tool(&context)),
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    crate::session::register_file_io_router(&harness, &router);
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    send(
        &mut client,
        json!({"type":"configure_file_io","id":1,"readText":true,"writeText":true}),
    )
    .await;
    assert_eq!(output.wait_for(|m| m["id"] == 1).await["success"], true);
    send(
        &mut client,
        json!({"type":"prompt","id":2,"message":"write then edit"}),
    )
    .await;
    let mut previous = Value::Null;
    for (operation, content) in [
        ("write_text_file", Some("original")),
        ("read_text_file", None),
        ("write_text_file", Some("edited")),
    ] {
        let request = output
            .wait_for(|m| {
                m["type"] == "file_io_request"
                    && m["requestId"] != previous
                    && !output.messages().iter().any(|closed| {
                        closed["type"] == "file_io_request_closed"
                            && closed["requestId"] == m["requestId"]
                    })
            })
            .await;
        assert_eq!(request["operation"], operation);
        assert_eq!(request["path"], "/workspace/buffer.txt");
        if let Some(content) = content {
            assert_eq!(request["content"], content);
        }
        let result = if operation == "read_text_file" {
            json!({"content":"original"})
        } else {
            json!({})
        };
        let reply_id = format!("reply-{}", request["requestId"].as_str().unwrap());
        send(
            &mut client,
            json!({"type":"file_io_response","id":reply_id,"requestId":request["requestId"],"result":result}),
        )
        .await;
        let reply = output.wait_for(|m| m["id"] == reply_id).await;
        assert_eq!(reply["command"], "file_io_response");
        assert_eq!(reply["data"]["accepted"], true);
        output
            .wait_for(|m| {
                m["type"] == "file_io_request_closed" && m["requestId"] == request["requestId"]
            })
            .await;
        previous = request["requestId"].clone();
    }
    assert_eq!(
        output.wait_for(|m| m["type"] == "agent_settled").await["outcome"],
        "completed"
    );
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_validation_is_responsive_and_root_abort_retains_worker_cleanup() {
    use crate::rpc::prompt_content::validation_test_hook::{Gate, ReleaseOnDrop};
    use rpi_tools::file_io::{FileIOErrorCode, FileIOOperation, FileIOReadRange};
    use std::time::Duration;
    for abort_root in [false, true] {
        let id = if abort_root {
            "validation-root-abort"
        } else {
            "validation-command-abort"
        };
        let gate = Gate::register(id);
        let _release = ReleaseOnDrop(gate.clone());
        let (harness, provider) = rpc_test_harness("unused", 0.0).await;
        let retained = harness.clone();
        let router = Arc::new(rpi_tools::file_io::FileIORouter::new());
        crate::session::register_file_io_router(&harness, &router);
        let ui = rpi_extensions::UiDialogMailbox::new();
        let (mut client, output, task) = start_test_rpc(harness, ui.clone());
        send(&mut client, json!({"type":"configure_file_io","id":"initial-config","readText":true,"writeText":false})).await;
        assert_eq!(
            output.wait_for(|m| m["id"] == "initial-config").await["success"],
            true
        );
        // This snapshot must remain client-authoritative after owner drop.
        let backend = router.select(FileIOOperation::Read).await.unwrap().unwrap();
        send(
            &mut client,
            json!({"type":"prompt","id":id,"contentBlocks":[png_block()]}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(3), gate.entered.cancelled())
            .await
            .unwrap();
        send(&mut client, json!({"type":"configure_file_io","id":"active-config","readText":false,"writeText":false})).await;
        assert!(
            output.wait_for(|m| m["id"] == "active-config").await["error"]
                .as_str()
                .unwrap()
                .contains("active")
        );
        send(
            &mut client,
            json!({"type":"set_model","id":"active-model","modelId":"other"}),
        )
        .await;
        assert!(
            output.wait_for(|m| m["id"] == "active-model").await["error"]
                .as_str()
                .unwrap()
                .contains("active")
        );
        send(&mut client, json!({"type":"ping","id":"during-validation"})).await;
        assert_eq!(
            output.wait_for(|m| m["id"] == "during-validation").await["success"],
            true
        );
        assert!(!gate.worker_finished.is_cancelled());
        if abort_root {
            task.abort();
            assert!(tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled());
            assert!(!ui.is_attached());
            // Cancelling the root must not drop/abort the run's worker owner.
            assert!(!gate.run_finished.is_cancelled());
            assert!(!gate.worker_finished.is_cancelled());
            gate.release();
            tokio::time::timeout(Duration::from_secs(3), gate.run_finished.cancelled())
                .await
                .unwrap();
        } else {
            send(&mut client, json!({"type":"abort","id":"abort-validation"})).await;
            assert_eq!(
                output.wait_for(|m| m["id"] == "abort-validation").await["success"],
                true
            );
            assert!(!gate.run_finished.is_cancelled());
            gate.release();
            tokio::time::timeout(Duration::from_secs(3), gate.run_finished.cancelled())
                .await
                .unwrap();
            let rejection = output.wait_for(|m| m["id"] == id).await;
            assert_eq!(rejection["success"], false);
            assert!(rejection["error"].as_str().unwrap().contains("aborted"));
            stop(&mut client, task).await;
        }
        assert!(gate.worker_finished.is_cancelled());
        assert_eq!(
            provider
                .state()
                .call_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(retained
            .session()
            .storage()
            .find_entries(&EntryQuery::default())
            .await
            .unwrap()
            .is_empty());
        assert!(retained
            .lane("main")
            .snapshot()
            .await
            .unwrap()
            .active
            .is_none());
        assert!(!output
            .messages()
            .iter()
            .any(|m| m["type"] == "agent_settled"
                || (m["id"] == id && m["data"]["accepted"] == true)));
        assert_eq!(
            backend
                .read_text(
                    "/workspace/no-host-fallback.txt",
                    FileIOReadRange::Complete,
                    &tokio_util::sync::CancellationToken::new()
                )
                .await
                .unwrap_err()
                .code,
            FileIOErrorCode::Disconnected
        );
        // Same router still selects client I/O, never a host fallback.
        assert!(router
            .select(FileIOOperation::Read)
            .await
            .unwrap()
            .is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_correlated_file_io_reply_preserves_unknown_field_rejection() {
    let router = Arc::new(rpi_tools::file_io::FileIORouter::new());
    let env = Arc::new(rpi_tools::InMemoryExecutionEnv::new());
    let context =
        rpi_tools::ExecutionToolContext::new(env.clone(), Some(env)).with_file_io(router.clone());
    let provider = FauxProvider::new(
        FauxScript::new()
            .with_tool_call("read", json!({"path":"/workspace/buffer.txt"}))
            .with_text("done"),
    );
    let harness = AgentHarness::create(rpi_harness::types::AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![rpi_harness::types::HarnessTool::new(
            rpi_tools::create_read_tool(&context, None),
        )],
        ..Default::default()
    })
    .await
    .unwrap();
    crate::session::register_file_io_router(&harness, &router);
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    send(
        &mut client,
        json!({"type":"configure_file_io","id":1,"readText":true,"writeText":false}),
    )
    .await;
    assert_eq!(output.wait_for(|m| m["id"] == 1).await["success"], true);
    send(
        &mut client,
        json!({"type":"prompt","id":2,"message":"read buffer"}),
    )
    .await;
    let request = output.wait_for(|m| m["type"] == "file_io_request").await;
    send(
        &mut client,
        json!({"type":"file_io_response","id":"bad-reply","requestId":request["requestId"],
        "result":{"content":"MUST NOT BE PERSISTED"},"unknown":true}),
    )
    .await;
    // A known malformed reply retires its waiter with InvalidResponse; accepted
    // means correlated/consumed, not successful file I/O.
    assert_eq!(
        output.wait_for(|m| m["id"] == "bad-reply").await["data"]["accepted"],
        true
    );
    output.wait_for(|m| m["type"] == "agent_settled").await;
    send(&mut client, json!({"type":"get_messages","id":3})).await;
    let history = output.wait_for(|m| m["id"] == 3).await.to_string();
    assert!(
        history.contains("invalid client file I/O response"),
        "{history}"
    );
    assert!(!history.contains("MUST NOT BE PERSISTED"));
    stop(&mut client, task).await;
}

#[tokio::test]
async fn production_parallel_admission_and_abort_before_validation_are_atomic() {
    let (harness, provider) = rpc_test_harness("unused", 0.0).await;
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    // One buffered read on a current-thread runtime: the run task cannot
    // validate/persist until the dispatcher yields after these control frames.
    client.write_all(b"{\"type\":\"prompt\",\"id\":1,\"contentBlocks\":[{\"type\":\"text\",\"text\":\"first\"}]}\n{\"type\":\"prompt\",\"id\":2,\"message\":\"second\"}\n{\"type\":\"abort\",\"id\":3}\n").await.unwrap();
    assert_eq!(output.wait_for(|m| m["id"] == 2).await["success"], false);
    assert_eq!(output.wait_for(|m| m["id"] == 3).await["success"], true);
    let rejected = output.wait_for(|m| m["id"] == 1).await;
    assert_eq!(rejected["success"], false);
    assert!(rejected["error"].as_str().unwrap().contains("aborted"));
    assert_eq!(
        provider
            .state()
            .call_count
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(!output
        .messages()
        .iter()
        .any(|m| m["type"] == "agent_settled"));
    stop(&mut client, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_command_panic_closes_transport_without_a_successful_settlement() {
    let (harness, _) = rpc_test_harness("must not run", 0.0).await;
    let _callback = harness
        .events()
        .on::<rpi_harness::events::RunStartEvent, _>(|_| {
            panic!("simulated admitted execution failure");
        });
    let (mut client, output, task) =
        start_test_rpc(harness, rpi_extensions::UiDialogMailbox::new());
    output.wait_for(|event| event["type"] == "ready").await;
    send(
        &mut client,
        json!({"type":"prompt", "id":"panic", "message":"hello"}),
    )
    .await;
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap(),
        1
    );
    assert!(!output
        .messages()
        .iter()
        .any(|event| event["type"] == "agent_settled"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_receipt_identifies_its_run_and_stale_stop_cannot_cancel_successor() {
    let (harness, _) = pending_read_harness(2).await;
    let (mut client, output, task) =
        start_test_rpc(harness.clone(), rpi_extensions::UiDialogMailbox::new());
    let ready = output.wait_for(|m| m["type"] == "ready").await;
    assert_eq!(ready["promptRunIdVersion"], 1);
    assert!(ready["supportedCommands"]
        .as_array()
        .unwrap()
        .contains(&json!("stop_run_if_current")));
    send(
        &mut client,
        json!({"type":"configure_file_io","id":"config","readText":true,"writeText":false}),
    )
    .await;
    assert_eq!(
        output.wait_for(|m| m["id"] == "config").await["success"],
        true
    );
    for (id, invalid) in [
        (
            "empty",
            json!({"type":"stop_run_if_current","id":"empty","runId":""}),
        ),
        (
            "missing",
            json!({"type":"stop_run_if_current","id":"missing"}),
        ),
        (
            "queue",
            json!({"type":"prompt","id":"queue","returnRunId":true,"streamingBehavior":"steer","message":"invalid"}),
        ),
    ] {
        send(&mut client, invalid).await;
        assert_eq!(output.wait_for(|m| m["id"] == id).await["success"], false);
    }
    let mut previous_read = Value::Null;
    let mut previous = json!("stale");
    for key in ["first", "second"] {
        send(
            &mut client,
            json!({"type":"prompt","message":key,"id":key,"returnRunId":true}),
        )
        .await;
        let receipt = output.wait_for(|m| m["id"] == key).await;
        let run = &receipt["data"]["runId"];
        assert_eq!(receipt["data"]["accepted"], true, "{receipt}");
        assert_eq!(run, &harness.active_operation_snapshot().unwrap().run_id);
        assert_ne!(run, &previous);
        output
            .wait_for(|m| m["type"] == "agent_start" && m["runId"] == *run)
            .await;
        let read = output
            .wait_for(|m| m["type"] == "file_io_request" && m["requestId"] != previous_read)
            .await;
        previous_read = read["requestId"].clone();
        for (target, valid) in [(&previous, false), (run, true)] {
            let id = format!("queue-{key}-{valid}");
            let mode = if key == "first" { "steer" } else { "followUp" };
            send(&mut client,json!({"id":id,"type":"queue_prompt_if_current","message":"only this attempt","deliverAs":mode,"runId":target})).await;
            let reply = output.wait_for(|m| m["id"] == id).await;
            assert_eq!(reply["success"], valid, "{reply}");
            if valid {
                assert_eq!(reply["data"]["runId"], *run);
                assert_eq!(reply["data"]["disposition"], "queued");
                assert!(reply["data"]["entryId"].is_string());
            }
        }
        if key == "second" {
            send(
                &mut client,
                json!({"type":"queue_message","id":"follow","deliverAs":"followUp","message":"keep"}),
            ).await;
            assert_eq!(
                output.wait_for(|m| m["id"] == "follow").await["success"],
                true
            );
        }
        let stale = format!("stale-{key}");
        send(
            &mut client,
            json!({"type":"stop_run_if_current","id":stale,"runId":previous}),
        )
        .await;
        assert_eq!(
            output.wait_for(|m| m["id"] == stale).await["data"]["stopped"],
            false
        );
        assert_eq!(run, &harness.active_operation_snapshot().unwrap().run_id);
        let stop_id = format!("stop-{key}");
        send(
            &mut client,
            json!({"type":"stop_run_if_current","id":stop_id,"runId":run}),
        )
        .await;
        assert_eq!(
            output.wait_for(|m| m["id"] == stop_id).await["data"],
            json!({"runId":run,"stopped":true})
        );
        let end = output
            .wait_for(|m| m["type"] == "agent_settled" && m["requestId"] == key)
            .await;
        assert_eq!(end["runId"], *run, "{end}");
        assert_eq!(end["outcome"], "aborted", "{end}");
        output
            .wait_for(|m| m["type"] == "file_io_request_closed" && m["requestId"] == previous_read)
            .await;
        let pending = harness.queued_messages().await.unwrap();
        assert!(pending.steering.is_empty());
        assert_eq!(pending.follow_up.len(), usize::from(key == "second"));
        previous = run.clone();
    }
    send(
        &mut client,
        json!({"type":"stop_run_if_current","id":"late","runId":previous}),
    )
    .await;
    assert_eq!(
        output.wait_for(|m| m["id"] == "late").await["data"]["stopped"],
        false
    );
    assert_eq!(
        harness.queued_messages().await.unwrap().follow_up[0].text,
        "keep"
    );
    stop(&mut client, task).await;
}
