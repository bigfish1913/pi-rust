//! CLIXML decoding against Windows PowerShell 5.1.
//!
//! The decoder serves both interpreters, but the tool resolves `pwsh` 7 first
//! whenever one is installed, so `powershell_encoded_command.rs` runs 7 on a
//! host that has both. This probe pins 5.1 through `RPI_POWERSHELL_PATH`: the
//! 5.1 shapes — module-loading progress records, no VT escapes, `_x000D_` line
//! endings — must not silently stop being covered.

#![cfg(windows)]

use std::sync::{Arc, Once};

use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentToolResult, TextContentOrImage};
use rpi_tools::{ExecutionToolContext, OsExecutionEnv};
use tokio_util::sync::CancellationToken;

/// Pin the interpreter once per process: the tool reads the override on every
/// call, so later probes inherit it without touching the environment again.
/// Every probe calls this first, which also keeps the write off a live call.
fn pin_windows_powershell_51() {
    static PIN: Once = Once::new();
    PIN.call_once(|| std::env::set_var("RPI_POWERSHELL_PATH", "powershell.exe"));
}

async fn run_result(command: &str) -> Result<AgentToolResult, AgentError> {
    pin_windows_powershell_51();
    let tmp = tempfile::tempdir().unwrap();
    let env = Arc::new(OsExecutionEnv::with_cwd(tmp.path().to_path_buf()));
    let tool = rpi_tools::create_powershell_tool(&ExecutionToolContext::new(env, None));
    tool.execute(
        "probe",
        serde_json::json!({ "command": command, "timeout": 30.0 }),
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await
}

fn text(result: &AgentToolResult) -> String {
    match &result.content[0] {
        TextContentOrImage::Text(text) => text.text.clone(),
        other => panic!("expected text output, got {other:?}"),
    }
}

fn assert_no_clixml(output: &str) {
    for noise in ["#< CLIXML", "<Objs", "</Objs>", "_x000D_", "&gt;", "&amp;"] {
        assert!(!output.contains(noise), "found {noise:?} in {output}");
    }
    assert!(!output.contains('\r'), "{output}");
}

#[tokio::test]
async fn clixml_records_decode_to_the_text_they_wrap() {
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
        run_result("Get-Item C:\\rpi-missing-clixml-ps51").await
    else {
        panic!("a missing path must fail");
    };
    let output = text(&result);
    assert_no_clixml(&output);
    assert!(output.contains("Cannot find path"), "{output}");
    assert_eq!(result.details["exit_code"], 1);
}

/// `Write-Host` text arrives on stdout; the information record only carries the
/// staged script path, so it must not reach the caller.
#[tokio::test]
async fn clixml_information_records_are_not_forwarded() {
    let result = run_result("Write-Host 'hi-51'; Write-Output done")
        .await
        .expect("Write-Host is not a failure");
    let output = text(&result);
    assert_no_clixml(&output);
    for noise in ["<S N=", "InformationRecord"] {
        assert!(!output.contains(noise), "found {noise:?} in {output}");
    }
    assert!(
        output.contains("hi-51") && output.contains("done"),
        "{output}"
    );
}

/// Truncation and the full-output spill happen inside the capture, so the
/// advertised file must hold decoded text too.
#[tokio::test]
async fn clixml_is_decoded_before_the_full_output_spill() {
    let command =
        "1..2100 | ForEach-Object { \"line $_\" }; Get-Item C:\\rpi-missing-clixml-ps51-spill";
    let Err(AgentError::StructuredTool(result)) = run_result(command).await else {
        panic!("a missing path must fail");
    };
    let path = result.details["full_output_path"]
        .as_str()
        .expect("large output must carry its full-output path");
    let spilled = std::fs::read_to_string(path).expect("read the full-output file");
    let _ = std::fs::remove_file(path);
    assert_no_clixml(&spilled);
    assert!(spilled.contains("Cannot find path"), "{spilled}");
}
