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

use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentToolResult, TextContentOrImage, ToolResultPartial};
use rpi_tools::{ExecutionToolContext, OsExecutionEnv};
use tokio_util::sync::CancellationToken;

/// Pin the interpreter once per test process: the tool reads the override on
/// every call, so later probes inherit it without touching the environment
/// again.
fn pin_windows_powershell_51() {
    static PIN: Once = Once::new();
    PIN.call_once(|| std::env::set_var("RPI_POWERSHELL_PATH", "powershell.exe"));
}

/// Run one command through the real tool and return its terminal result.
async fn run_result(command: &str) -> Result<AgentToolResult, AgentError> {
    pin_windows_powershell_51();
    let tmp = tempfile::tempdir().unwrap();
    let env = Arc::new(OsExecutionEnv::with_cwd(tmp.path().to_path_buf()));
    let context = ExecutionToolContext::new(env, None);
    let tool = rpi_tools::create_powershell_tool(&context);
    tool.execute(
        "probe",
        serde_json::json!({ "command": command, "timeout": 30.0 }),
        CancellationToken::new(),
        Arc::new(|_update: ToolResultPartial| {}),
    )
    .await
}

fn text(result: &AgentToolResult) -> String {
    match &result.content[0] {
        TextContentOrImage::Text(text) => text.text.clone(),
        other => panic!("expected text output, got {other:?}"),
    }
}

async fn run(command: &str) -> String {
    let result = run_result(command)
        .await
        .expect("PowerShell tool must not report a parser/command error");
    text(&result)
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

/// The staged script is dot-sourced, so the wrapper used to report the
/// dot-source call's success and turn every one of these failures into
/// `isError: false`. Keep the check on `details`, not just the message: a
/// transcript could contain an error record while the tool still claimed
/// success.
#[tokio::test]
async fn failed_commands_report_a_failing_exit_code() {
    for command in [
        "cmd /c exit 7",
        "Get-Item C:\\rpi-missing-exit-status",
        "Write-Error 'failed'",
        // Windows PowerShell 5.1 turns redirected native stderr into error
        // records; a real exit 7 must still fail.
        "cmd /c \"echo progress 1>&2 & exit 7\" 2>&1 | Select-Object -Last 3",
        // A native failure without the stderr redirect must fail too.
        "cmd /c \"echo progress 1>&2 & exit 7\"",
        // A terminating error is already an error; the suffix must not turn it
        // into a success by running after the throw.
        "throw \"failed\"",
        // An explicit `exit` ends the script before the suffix runs, so the
        // dot-source wrapper can only report 1. Pinned because "the tool now
        // fails" must not accidentally imply "the tool reports N".
        "exit 5",
        // Unfinished statements are parse errors: nothing may run. Without the
        // suffix's lone `;` line, the suffix would be read as a continuation of
        // the pipeline and the first statement could execute.
        "Get-ChildItem |",
        "Write-Output ('ran-' + 'marker'); Get-ChildItem |",
    ] {
        let Err(error) = run_result(command).await else {
            panic!("{command:?} must report a failing command");
        };
        let AgentError::StructuredTool(result) = error else {
            panic!("{command:?}: expected structured tool output, got {error:?}");
        };
        assert_eq!(
            result.details["failure_kind"], "command_failed",
            "{command:?}: {}",
            result.details
        );
        assert!(
            result.details["exit_code"]
                .as_i64()
                .is_some_and(|code| code != 0),
            "{command:?}: {}",
            result.details
        );
    }
}

/// A failing native command keeps its own exit code, so a caller can tell
/// `cmd /c exit 2` from an unparsable script. A cmdlet failure has no native
/// code to report and stays 1.
#[tokio::test]
async fn native_failures_keep_their_exit_code() {
    for (command, expected) in [
        ("cmd /c exit 7", 7),
        ("cmd /c \"echo progress 1>&2 & exit 7\"", 7),
        (
            "cmd /c \"echo progress 1>&2 & exit 7\" 2>&1 | Select-Object -Last 3",
            7,
        ),
        ("Get-Item C:\\rpi-missing-exit-status", 1),
    ] {
        let Err(AgentError::StructuredTool(result)) = run_result(command).await else {
            panic!("{command:?} must report a failing command");
        };
        assert_eq!(
            result.details["exit_code"].as_i64(),
            Some(expected),
            "{command:?}: {}",
            result.details
        );
    }
}

#[tokio::test]
async fn successful_commands_stay_successful() {
    for (command, expected) in [
        ("Write-Output ok", "ok"),
        // The #8842 shape: a successful native command whose stderr was
        // redirected must not become a failure.
        (
            "cmd /c \"echo progress 1>&2 & exit 0\" 2>&1 | Select-Object -Last 3",
            "progress",
        ),
        (
            "Set-StrictMode -Version Latest; cmd /c \"echo strict 1>&2 & exit 0\" 2>&1",
            "strict",
        ),
        // The rest of the #8842 matrix: discarding stderr, capturing the
        // pipeline in a variable, a previous cmdlet failure, and a stale native
        // exit code followed by a successful statement all stay successful.
        ("cmd /c \"echo discarded 1>&2 & exit 0\" 2>$null", ""),
        ("$output = cmd /c \"echo captured 1>&2 & exit 0\" 2>&1", ""),
        (
            "Get-Item C:\\rpi-missing-then-ok; cmd /c \"echo after-failure 1>&2 & exit 0\" 2>&1",
            "after-failure",
        ),
        (
            "cmd /c \"echo stale 1>&2 & exit 7\"; Write-Output done",
            "done",
        ),
        ("exit 0", ""),
        // A finished statement followed by a comment stays valid PowerShell.
        ("Write-Output done # comment", "done"),
    ] {
        let result = run_result(command)
            .await
            .unwrap_or_else(|error| panic!("{command:?} must succeed: {error:?}"));
        let output = text(&result);
        assert!(
            output.contains(expected),
            "{command:?}: expected {expected:?} in {output:?}"
        );
    }
}
