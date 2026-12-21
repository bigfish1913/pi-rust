//! Run with `RPI_EVENT_PLUGIN_DIR` pointing at the event-enabled Todo and Run
//! Stats libraries. Ordinary builds need no companion checkout or network.
use rpi_cli::{
    args::Args,
    config::AgentHome,
    session::{build, reload_extension_resources, ReloadContext},
};
use rpi_plugin_sdk::{StbString, StbStringRef};
use serde_json::{json, Value};
use std::path::PathBuf;

fn stats_command(context: &ReloadContext, args: &str) -> String {
    let session = context.extension_session.lock().unwrap().clone();
    let stats = session
        .snapshot()
        .unwrap()
        .commands()
        .iter()
        .find(|c| c.name == "stats")
        .unwrap();
    let mut out = StbString::empty();
    let rc = (stats.handler)(
        StbStringRef::from_str(&json!({"command":"stats","args":args}).to_string()),
        &mut out,
        stats.user_data,
    );
    // SAFETY: matching SDK command ABI transfers this buffer to the host.
    let out = unsafe {
        rpi_plugin_sdk::callbacks::OwnedString::from_raw(
            out,
            Some(rpi_extensions::host_free_string),
        )
    };
    assert_eq!(rc, 0);
    serde_json::from_str::<Value>(&out.as_str_lossy()).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned()
}
async fn mutate(harness: &rpi_harness::agent_harness::AgentHarness, args: Value) {
    let todo = harness
        .session_tools(&["todo".into()])
        .unwrap()
        .pop()
        .unwrap();
    let call = serde_json::from_value(
        json!({"name":"todo","id":uuid::Uuid::new_v4().to_string(),"arguments":args}),
    )
    .unwrap();
    let (result, error) = harness
        .call_session_tool(call, todo, harness.session_id(), Default::default())
        .await
        .unwrap();
    assert!(!error, "{:?}", result.content);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn todo_updates_only_authorized_stats_and_rechecks_routes_after_reload() {
    let Some(path) = std::env::var_os("RPI_EVENT_PLUGIN_DIR") else {
        eprintln!("SKIP: set RPI_EVENT_PLUGIN_DIR to run two real native plugins");
        return;
    };
    let library = |name: &str| {
        PathBuf::from(&path)
            .join(format!(
                "{}{name}{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_SUFFIX
            ))
            .canonicalize()
            .unwrap()
    };
    let todo = library("rpi_todo");
    let stats = library("rpi_run_stats");
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let home = AgentHome::from_option(Some(root.path().to_owned())).unwrap();
    let policy = root.path().join("plugin-events.json");
    let grant = json!([{"from":todo,"to":stats,"topic":"todo.changed"}]);
    let project = cwd.path().join(".rpi");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("plugin-events.json"), grant.to_string()).unwrap();
    let resolved = rpi_cli::provider::resolve(
        &home,
        Some("anthropic"),
        Some(rpi_cli::provider::DEFAULT_MODEL_ID),
        None,
        Some("offline-fixture"),
        None,
    )
    .unwrap();
    let args = Args {
        no_session: true,
        no_context_files: true,
        no_skills: true,
        no_prompt_templates: true,
        dev_local_only: true,
        tools: Some(vec!["todo".into()]),
        extension: vec![todo, stats],
        ..Default::default()
    };
    let (harness, _events, context) = build(&home, &resolved, &args, cwd.path(), true)
        .await
        .unwrap();
    let add = json!({"action":"add","text":"private task"});
    mutate(&harness, add.clone()).await;
    let empty = "尚未收到任务进度";
    assert_eq!(stats_command(&context, "todos"), empty);
    std::fs::write(&policy, grant.to_string()).unwrap();
    assert!(
        !reload_extension_resources(&harness, &context)
            .await
            .had_errors
    );
    assert_eq!(stats_command(&context, "todos"), empty);
    for (params, expected) in [
        (add.clone(), "Todo: 0/2"),
        (json!({"action":"toggle","id":0}), "Todo: 1/2"),
    ] {
        mutate(&harness, params).await;
        let mut last = String::new();
        for _ in 0..100 {
            last = stats_command(&context, "todos");
            if last == expected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(last, expected);
    }
    stats_command(&context, "on");
    let panels = context.ext_status.panels();
    assert!(panels
        .values()
        .any(|panel| panel.lines.iter().any(|line| line.contains("Todo: 1/2"))));
    assert!(!format!("{panels:?}").contains("private task"));
    std::fs::write(&policy, "[{}]").unwrap();
    let invalid = reload_extension_resources(&harness, &context).await;
    assert!(
        !invalid.had_errors
            && invalid
                .details
                .iter()
                .any(|text| text.contains("plugin-events.json"))
    );
    mutate(&harness, add.clone()).await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(stats_command(&context, "todos"), empty);
    std::fs::remove_file(policy).unwrap();
    assert!(
        !reload_extension_resources(&harness, &context)
            .await
            .had_errors
    );
    mutate(&harness, add).await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(stats_command(&context, "todos"), empty);
    let session = context.extension_session.lock().unwrap().clone();
    session.begin_shutdown();
}
