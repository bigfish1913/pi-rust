//! Review #270: real `-EncodedCommand` regressions for scripts whose first
//! statement must stay first (`using namespace`, `param(...)`). Prepending the
//! progress-preference assignment used to turn both into parser/command errors,
//! sometimes with exit code 0 — so these probes assert stdout **and** stderr,
//! not just the process status or the base64 round trip.
//!
//! They need a real Windows PowerShell, so they are compiled and run only on
//! Windows CI (`cargo check --workspace --all-targets` covers compilation
//! there, `windows-latest` hosts ship both `pwsh` and `powershell.exe`).
//!
//! The console-code-page regression (#622) only exists under 5.1, and the tool
//! resolves `pwsh` 7 first when one is installed. Every probe pins 5.1 through
//! `RPI_POWERSHELL_PATH`, so the coverage cannot silently move to 7 on a host
//! that has both.

#![cfg(windows)]

use std::sync::{Arc, Once};

/// Pin the interpreter once per test process: the tool reads the override on
/// every call, so later probes inherit it without touching the environment
/// again.
fn pin_windows_powershell_51() {
    static PIN: Once = Once::new();
    PIN.call_once(|| std::env::set_var("RPI_POWERSHELL_PATH", "powershell.exe"));
}

use rpi_agent::types::{TextContentOrImage, ToolResultPartial};
use rpi_tools::{ExecutionToolContext, OsExecutionEnv};
use tokio_util::sync::CancellationToken;

async fn run(command: &str) -> String {
    pin_windows_powershell_51();
    let tmp = tempfile::tempdir().unwrap();
    let env = Arc::new(OsExecutionEnv::with_cwd(tmp.path().to_path_buf()));
    let context = ExecutionToolContext::new(env, None);
    let tool = rpi_tools::create_powershell_tool(&context);
    let result = tool
        .execute(
            "review270",
            serde_json::json!({ "command": command, "timeout": 30.0 }),
            CancellationToken::new(),
            Arc::new(|_update: ToolResultPartial| {}),
        )
        .await
        .expect("PowerShell tool must not report a parser/command error");
    match &result.content[0] {
        TextContentOrImage::Text(text) => text.text.clone(),
        other => panic!("expected text output, got {other:?}"),
    }
}

async fn assert_real_stdout_and_empty_stderr(command: &str, expected_stdout: &str) -> String {
    let output = run(command).await;
    assert!(
        output.contains(expected_stdout),
        "script must produce its expected stdout: {output}"
    );
    // The tool combines stdout+stderr; an error record from `param` being
    // parsed as a command, or a ParserError for `using`, would surface here
    // even when the child exits 0.
    for noise in [
        "ParserError",
        "A 'using' statement must appear before any other statements",
        "The term 'param' is not recognized",
        "NativeCommandError",
        "CLIXML",
    ] {
        assert!(
            !output.contains(noise),
            "encoded-command wrapper must not corrupt {command:?}: found {noise:?} in {output}"
        );
    }
    output
}

#[tokio::test]
async fn using_namespace_stays_the_first_statement() {
    let output = assert_real_stdout_and_empty_stderr(
        "using namespace System.Text\n[StringBuilder]::new().GetType().Name\n",
        "StringBuilder",
    )
    .await;
    assert!(
        output.trim() == "StringBuilder" || output.lines().any(|l| l.trim() == "StringBuilder"),
        "expected a clean StringBuilder line: {output}"
    );
}

#[tokio::test]
async fn param_block_stays_the_first_statement() {
    assert_real_stdout_and_empty_stderr("param([string]$Name='ok')\nWrite-Output $Name\n", "ok")
        .await;
}

/// Windows PowerShell 5.1 encodes its own text with the console code page
/// (GBK on zh-CN, CP437 on en-US), so a character outside it used to reach the
/// tool as `?`. The wrapper asks for UTF-8 before the script runs.
#[tokio::test]
async fn console_output_keeps_characters_outside_the_ansi_code_page() {
    let output = run("Write-Output '中文 ✓'\n[Console]::Error.WriteLine('错误 ✓')\n").await;
    assert!(
        output.contains('✓'),
        "a character outside the console code page was replaced: {output:?}"
    );
    assert!(
        !output.contains('\u{fffd}'),
        "output bytes could not be decoded: {output:?}"
    );
    assert!(
        output.contains("中文") && output.contains("错误"),
        "CJK text must survive both streams: {output:?}"
    );
}
