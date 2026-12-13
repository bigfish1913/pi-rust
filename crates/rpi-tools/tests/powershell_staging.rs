//! The PowerShell tool stages the caller's script in a temp directory it owns
//! and must remove that directory on every exit path.
//!
//! Two regressions are pinned here:
//! - cleanup forwarded the tool's cancellation token, so `remove` aborted and
//!   an interrupted command left `rpi-ps-*/script.ps1` (the caller's script
//!   text) in the OS temp dir;
//! - staging used `create_temp_file` and then removed `path.parent()`, which is
//!   only safe for the OS backend's isolated `tmp-*` directory. The
//!   `ExecutionEnv` contract lets a backend return a file directly in a shared
//!   temp directory, so the tool now creates and owns the directory itself.
//!
//! The in-memory backend makes both paths deterministic: no PowerShell process
//! is spawned, and the fake shell reports cancellation through its delay.

#![cfg(windows)]

use std::sync::Arc;
use std::time::Duration;

use rpi_agent::error::AgentError;
use rpi_agent::types::ToolResultPartial;
use rpi_tools::{ExecutionToolContext, FileSystem, InMemoryExecutionEnv, ShellScript};
use tokio_util::sync::CancellationToken;

fn context() -> (Arc<InMemoryExecutionEnv>, ExecutionToolContext) {
    let env = Arc::new(InMemoryExecutionEnv::with_cwd("/tmp/work".into()));
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
    let ctx = ExecutionToolContext::new(env_dyn, None);
    (env, ctx)
}

/// Directories the tool staged under the backend's temp root, sorted.
async fn staged_dirs(env: &InMemoryExecutionEnv) -> Vec<String> {
    let mut names: Vec<String> = env
        .list_dir("/tmp", None)
        .await
        .expect("the temp root stays listable")
        .into_iter()
        .map(|entry| entry.name)
        .filter(|name| name.starts_with("rpi-ps-"))
        .collect();
    names.sort();
    names
}

/// The in-memory temp root is created explicitly so a cleanup that removes its
/// parent becomes observable instead of merely failing.
async fn temp_root(env: &InMemoryExecutionEnv) {
    env.create_dir("/tmp", false, None).await.unwrap();
}

#[tokio::test]
async fn a_completed_command_removes_its_staged_directory() {
    let (env, ctx) = context();
    temp_root(&env).await;
    // The tool hands the backend an encoded wrapper, so match every command.
    env.register_shell("", ShellScript::success("ok")).await;
    let tool = rpi_tools::create_powershell_tool(&ctx);

    let result = tool
        .execute(
            "ps-completed",
            serde_json::json!({ "command": "Write-Output ok" }),
            CancellationToken::new(),
            Arc::new(|_update: ToolResultPartial| {}),
        )
        .await;
    assert!(result.is_ok(), "a successful command must stay successful");

    assert!(
        staged_dirs(&env).await.is_empty(),
        "a completed command left its staged directory behind"
    );
    assert!(
        env.exists("/tmp", None).await.unwrap(),
        "cleanup must not remove the backend's shared temp directory"
    );
}

#[tokio::test]
async fn a_cancelled_command_removes_its_staged_directory() {
    let (env, ctx) = context();
    temp_root(&env).await;
    // The tool hands the backend an encoded wrapper, so match every command.
    env.register_shell(
        "",
        ShellScript {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
            delay_ms: Some(5_000),
        },
    )
    .await;
    let tool = rpi_tools::create_powershell_tool(&ctx);

    let signal = CancellationToken::new();
    let cancelled = signal.clone();
    let handle = tokio::spawn(async move {
        tool.execute(
            "ps-cancelled",
            serde_json::json!({ "command": "Start-Sleep -Seconds 30" }),
            cancelled,
            Arc::new(|_update: ToolResultPartial| {}),
        )
        .await
    });

    // Cancel only after staging is visible and holds the caller's command, so
    // the test cannot pass because the command never started or the file was
    // empty.
    let mut staged = None;
    for _ in 0..200 {
        if let Some(entry) = env
            .list_dir("/tmp", None)
            .await
            .expect("the temp root stays listable")
            .into_iter()
            .find(|entry| entry.name.starts_with("rpi-ps-"))
        {
            staged = Some(entry.path.join("script.ps1"));
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let staged = staged.expect("the tool never staged a script");
    let script = env
        .read_text_file(&staged.to_string_lossy(), None)
        .await
        .expect("the staged script is readable before cancellation");
    assert!(
        script.contains("Start-Sleep -Seconds 30"),
        "the staged file must hold the caller's command: {script:?}"
    );
    signal.cancel();

    let error = handle
        .await
        .expect("the execute task joins")
        .expect_err("a cancelled command must be an error");
    let AgentError::StructuredTool(result) = error else {
        panic!("expected a structured tool result, got {error:?}");
    };
    assert_eq!(result.details["failure_kind"], "cancelled");
    assert!(
        result.details.get("exit_code").is_none(),
        "a cancelled command has no exit code: {}",
        result.details
    );
    assert!(
        staged_dirs(&env).await.is_empty(),
        "a cancelled command left its staged script behind: {:?}",
        staged_dirs(&env).await
    );
    assert!(
        env.exists("/tmp", None).await.unwrap(),
        "cleanup must not remove the backend's shared temp directory"
    );
}
