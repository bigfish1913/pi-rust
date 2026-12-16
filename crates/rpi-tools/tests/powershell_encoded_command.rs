//! Review #270: real `-EncodedCommand` regressions for scripts whose first
//! statement must stay first (`using namespace`, `param(...)`). Prepending the
//! progress-preference assignment used to turn both into parser/command errors,
//! sometimes with exit code 0 — so these probes assert stdout **and** stderr,
//! not just the process status or the base64 round trip.
//!
//! Run these tests on Windows with both Windows PowerShell 5.1 and pwsh.
//! The console-code-page regression (#622) specifically needs 5.1.

#![cfg(windows)]

use std::sync::Arc;

use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentToolResult, TextContentOrImage, ToolResultPartial};
use rpi_tools::{ExecutionToolContext, OsExecutionEnv};
use tokio_util::sync::CancellationToken;

/// Run one command through the real tool and return its terminal result.
async fn run_result(command: &str) -> Result<AgentToolResult, AgentError> {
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
        "Write-Error 'failed' # `",
        "Set-StrictMode -Version Latest; Write-Error 'failed'",
        "Set-StrictMode -Version Latest; Get-Item ./rpi-missing-exit-status",
        "end { Write-Error 'failed' }",
        "process { Write-Error 'failed' }",
        // Windows PowerShell 5.1 turns redirected native stderr into error
        // records; a real exit 7 must still fail.
        "cmd /c \"echo progress 1>&2 & exit 7\" 2>&1 | Select-Object -Last 3",
        // A native failure without the stderr redirect must fail too.
        "cmd /c \"echo progress 1>&2 & exit 7\"",
        // A terminating error is already an error; the suffix must not turn it
        // into a success by running after the throw.
        "throw \"failed\"",
        // An explicit `exit` bypasses the check. Require failure, not a specific code.
        "exit 5",
        // Parse the original script before inserting the status check.
        "Get-ChildItem |",
        "Write-Output ('ran-' + 'marker'); Get-ChildItem |",
    ] {
        let Err(error) = run_result(command).await else {
            panic!("{command:?} must report a failing command");
        };
        let AgentError::StructuredTool(result) = error else {
            panic!("{command:?}: expected structured tool output, got {error:?}");
        };
        let output = text(&result);
        assert!(!output.contains("ran-marker"), "{command:?}: {output}");
        assert!(
            !output.contains("VariableIsUndefined"),
            "{command:?}: {output}"
        );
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
        ("end { cmd /c exit 7 }", 7),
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
        ("[CmdletBinding()]\nparam()\nbegin { $value = 'started' }\nend { if ($value) { Write-Output 'done' } } # }", "done"),
        ("process { Write-Output 'done' }", "done"),
        ("begin { Write-Output 'done' }", "done"),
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

/// Windows PowerShell 5.1 serializes the error and warning streams as CLIXML
/// whenever stderr is redirected. The envelope is a transport detail, not the
/// command's text: forwarding it makes a successful command whose native
/// stderr was redirected look like a failure, and hides every failing cmdlet's
/// message behind `_x000D__x000A_` escapes.
#[tokio::test]
async fn clixml_envelopes_are_decoded_for_successful_commands() {
    let result = run_result("Write-Warning 'careful'; Write-Output done")
        .await
        .expect("a warning is not a failure");
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(
        output.contains("careful") && output.contains("done"),
        "{output}"
    );

    let result = run_result("cmd /c \"echo warn 1>&2 & exit 0\" 2>&1")
        .await
        .expect("a successful native command must stay successful");
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(output.contains("warn"), "{output}");
}

#[tokio::test]
async fn clixml_failures_keep_the_readable_message() {
    let Err(AgentError::StructuredTool(result)) =
        run_result("Get-Item C:\\rpi-missing-clixml-xyz").await
    else {
        panic!("a missing path must fail");
    };
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(output.contains("Cannot find path"), "{output}");
    assert_eq!(result.details["exit_code"], 1);

    let Err(AgentError::StructuredTool(result)) = run_result("Write-Error 'boom'").await else {
        panic!("Write-Error must fail");
    };
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(output.contains("boom"), "{output}");
}

/// Truncation and the full-output spill happen inside the capture, so the
/// decoder must run there too; otherwise the preview is readable while the
/// file it advertises is still XML.
#[tokio::test]
async fn clixml_is_decoded_before_the_full_output_spill() {
    let command = "1..2100 | ForEach-Object { \"line $_\" }; Get-Item C:\\rpi-missing-clixml-spill";
    let Err(AgentError::StructuredTool(result)) = run_result(command).await else {
        panic!("a missing path must fail");
    };
    let output = text(&result);
    assert_no_clixml(&output);
    let path = result.details["full_output_path"]
        .as_str()
        .expect("large output must carry its full-output path");
    let spilled = std::fs::read_to_string(path).expect("read the full-output file");
    let _ = std::fs::remove_file(path);
    assert_no_clixml(&spilled);
    assert!(spilled.contains("Cannot find path"), "{spilled}");
}

fn assert_no_clixml(output: &str) {
    for noise in [
        "#< CLIXML",
        "<Objs",
        "</Objs>",
        "_x000D_",
        "&gt;",
        "&amp;",
        // pwsh 7 embeds its VT sequences as `_x001B_` escapes; a leftover
        // sequence means the sanitizer ran before the decoder.
        "\u{1b}",
        "[31;1m",
    ] {
        assert!(!output.contains(noise), "found {noise:?} in {output}");
    }
    assert!(!output.contains('\r'), "{output}");
}

/// `Write-Host` reaches stdout as text and stderr as an information record.
/// The record carries the staged script path, so it must not survive.
#[tokio::test]
async fn clixml_information_records_are_not_forwarded() {
    let result = run_result("Write-Host 'hi-host'; Write-Output done")
        .await
        .expect("Write-Host is not a failure");
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(
        output.contains("hi-host") && output.contains("done"),
        "{output}"
    );
    for noise in ["<S N=", "InformationRecord"] {
        assert!(!output.contains(noise), "found {noise:?} in {output}");
    }
}

/// The serializers escape characters outside the BMP as two surrogate
/// escapes; leaving them literal puts `_xD83D__xDE00_` in the caller's text.
#[tokio::test]
async fn clixml_error_text_keeps_astral_characters() {
    let Err(AgentError::StructuredTool(result)) =
        run_result("Write-Error 'emoji \u{1F600} ok'").await
    else {
        panic!("Write-Error must fail");
    };
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(
        output.contains('\u{1F600}'),
        "astral character lost: {output}"
    );
}
