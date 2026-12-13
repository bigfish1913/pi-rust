//! Optional Windows PowerShell tool, matching upstream's `powershell` tool.
//! The command is passed through `-EncodedCommand` so quotes and newlines in
//! user input cannot be reinterpreted by the outer Bash transport.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rpi_agent::agent_tool::AgentTool;
use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentToolResult, ToolResultPartial};
use rpi_ai::types::Tool;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::env::{ExecutionEnv, FileContent, ShellOverride};
use crate::error::ExecutionErrorCode;
use crate::shell_output::{execute_shell_with_capture, ShellCaptureOptions, ShellCaptureResult};
use crate::tools::bash::{build_shell_output, shell_failure, shell_result, BashFailureKind};
use crate::tools::tool_context::ExecutionToolContext;

#[derive(Debug, Clone, JsonSchema, Deserialize)]
pub struct PowerShellInput {
    pub command: String,
    /// Brief description of what this command does (5–10 words), shown to the
    /// user in the collapsed tool row. Optional; the host falls back to the
    /// command text when omitted.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub timeout: Option<f64>,
}

pub struct PowerShellTool {
    schema: Tool,
    env: Arc<dyn crate::env::ExecutionEnv>,
}

impl PowerShellTool {
    fn schema() -> Tool {
        Tool {
            name: "powershell".into(),
            description: "Execute a PowerShell command on Windows. Returns stdout and stderr. Prefer bash for file/text work; use this only for PowerShell object operations (registry, COM/WMI, scheduled tasks, .NET). Always pass `description`: a concise 5-10 word summary of the command's purpose; hosts show it in the collapsed tool row."
                .into(),
            parameters: rpi_ai::types::Schema::new(
                serde_json::to_value(schemars::schema_for!(PowerShellInput)).unwrap_or_default(),
            ),
            constrained_sampling: None,
        }
    }
}

pub fn create_powershell_tool(context: &ExecutionToolContext) -> Arc<dyn AgentTool> {
    Arc::new(PowerShellTool {
        schema: PowerShellTool::schema(),
        env: context.env().clone(),
    })
}

/// Resolve the PowerShell executable: prefer `pwsh` on PATH, then the fixed
/// `%ProgramFiles%\PowerShell\7\pwsh.exe` install location, then the Windows
/// PowerShell 5.1 fallback.
///
/// The fixed-path-only lookup (before this change) missed scoop/winget/user
/// installs that put pwsh 7 on PATH but not in `%ProgramFiles%`, so every call
/// silently ran 5.1: CLIXML/progress-stream noise, ANSI-GBK output and
/// `NativeCommandError` wrapping. Pure function so the resolution order is
/// testable on every host OS.
///
/// `RPI_POWERSHELL_PATH` pins the interpreter when the search picks the wrong
/// one. It is used verbatim (a path or a program name), so a host with a
/// shadowing `pwsh` and a user who needs 5.1 do not have to edit `PATH`.
const PROGRAM_OVERRIDE_ENV: &str = "RPI_POWERSHELL_PATH";

fn resolve_powershell_program(
    program_override: Option<&str>,
    program_files: Option<&str>,
    path: Option<&str>,
) -> PathBuf {
    if let Some(program) = program_override
        .map(str::trim)
        .filter(|program| !program.is_empty())
    {
        return PathBuf::from(program);
    }
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join("pwsh.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Some(program_files) = program_files {
        let candidate = PathBuf::from(program_files).join("PowerShell/7/pwsh.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

/// Wrapper sent via `-EncodedCommand`: set the progress preference and UTF-8
/// console output, then run the staged script file in the caller's scope. The
/// user's script is never concatenated into this text, so `using`/`param` and
/// every other first-statement construct keep their original positions.
///
/// Windows PowerShell 5.1 encodes its own text with the console code page
/// (GBK on zh-CN, CP437 on en-US), which replaces characters outside that code
/// page with `?`. Asking for UTF-8 first matches pwsh 7 and the decoder's
/// UTF-8-first rule; a host that cannot switch code pages keeps 5.1's default
/// instead of losing the whole tool call.
fn build_wrapper_command(script_path: &str) -> String {
    let escaped = script_path.replace('\'', "\u{27}\u{27}");
    format!(
        "$ProgressPreference='SilentlyContinue'; try {{ [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 }} catch {{}}; . '{escaped}'"
    )
}

/// Restore the `-Command` exit rule for a dot-sourced staged script.
///
/// The wrapper runs the script with `. 'file'`, and the dot-source call reports
/// its own success: a script whose last statement failed (`cmd /c exit 7`,
/// `Get-Item missing`, `Write-Error`) still exits 0. Windows PowerShell 5.1
/// additionally turns redirected native stderr into error records and clears
/// `$?`, so `git push 2>&1 | Select-Object -Last 3` would look failed although
/// the native command exited 0 (upstream issue #8842). This suffix runs last
/// inside the staged file and maps those cases back to the exit codes
/// `-Command` reports: 0 when the last statement succeeded, or when the only
/// failure was such a stderr record and the native command exited 0; the native
/// exit code when the last statement was a failing native command (`cmd /c exit
/// 7` reports 7, not 1); 1 otherwise.
///
/// The leading `;` line keeps an unfinished last statement (`Get-ChildItem |`)
/// a parse error instead of letting it continue into the suffix and run. A
/// command that ends in a backtick would also continue into the suffix, so it
/// gets no suffix. An explicit `exit N` terminates the script before the
/// suffix; the dot-source wrapper reports that as 1, not N.
///
/// A native failure is reported through `$host.SetShouldExit`, not `exit N`:
/// under `-EncodedCommand` a nested `exit N` collapses to 1, while the host
/// request keeps N and still lets the script finish normally instead of
/// terminating the process with output still buffered. A cmdlet failure that
/// follows an earlier failing native command reports that earlier code, not 1
/// (`$LASTEXITCODE` is the only code left in scope); both are failures.
const EXIT_STATUS_SUFFIX: &str = "\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and (\"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\")) { exit 0 }\nif ($LASTEXITCODE) { try { $host.SetShouldExit($LASTEXITCODE) } catch { exit 1 } } else { exit 1 }";

/// Stage the caller's script verbatim at the top of the file, then append the
/// exit-status suffix. The UTF-8 BOM makes Windows PowerShell 5.1 decode the
/// file as UTF-8 instead of the legacy ANSI codepage.
fn build_staged_script(command: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(command.len() + 3 + EXIT_STATUS_SUFFIX.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(command.as_bytes());
    if !command.ends_with('`') {
        bytes.extend_from_slice(EXIT_STATUS_SUFFIX.as_bytes());
    }
    bytes
}

#[async_trait]
impl AgentTool for PowerShellTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "powershell"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if !cfg!(windows) {
            return Err(AgentError::Tool(
                "PowerShell tool is only available on Windows".into(),
            ));
        }
        let input: PowerShellInput = serde_json::from_value(params)
            .map_err(|e| AgentError::Validation(format!("powershell input invalid: {e}")))?;
        // Stage the caller's script verbatim in its own file and run it from a
        // tiny wrapper. Prepending the preference directly would put an
        // executable statement before constructs that must be first in their
        // script (`using`, `param`), a ParserError regression the reviewer
        // demonstrated with real `-EncodedCommand` invocations. With the file
        // indirection the wrapped command is always the same shape, and the
        // caller's bytes reach PowerShell untouched (UTF-8 BOM for 5.1).
        // The tool owns this directory, so cleanup can remove it wholesale:
        // `create_temp_file` may return a file in a backend's *shared* temp
        // directory, where removing the parent is not safe.
        let staged_dir = self
            .env
            .create_temp_dir(Some("rpi-ps-"), Some(&signal))
            .await
            .map_err(|e| AgentError::Tool(format!("create staged PowerShell directory: {e}")))?;
        let staged_path = staged_dir.join("script.ps1");
        if let Err(error) = self
            .env
            .write_file(
                &staged_path.to_string_lossy(),
                FileContent::Bytes(build_staged_script(&input.command)),
                Some(&signal),
            )
            .await
        {
            remove_staged_script(&self.env, &staged_dir).await;
            return Err(AgentError::Tool(format!(
                "stage PowerShell script: {error}"
            )));
        }
        let script = build_wrapper_command(&staged_path.to_string_lossy());
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = STANDARD.encode(utf16);
        let command = encoded;
        let program = if cfg!(windows) {
            resolve_powershell_program(
                std::env::var(PROGRAM_OVERRIDE_ENV).ok().as_deref(),
                std::env::var("ProgramFiles").ok().as_deref(),
                std::env::var("PATH").ok().as_deref(),
            )
        } else {
            PathBuf::from("powershell.exe")
        };
        let outcome = execute_shell_with_capture(
            &self.env,
            &command,
            ShellCaptureOptions {
                shell: Some(ShellOverride {
                    program,
                    args: vec![
                        "-NoLogo".into(),
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-ExecutionPolicy".into(),
                        "Bypass".into(),
                        "-EncodedCommand".into(),
                    ],
                }),
                cwd: Some(self.env.cwd().to_path_buf()),
                env: None,
                inherit_env: true,
                timeout: input.timeout,
                cancel: Some(&signal),
                on_chunk: None,
                return_execution_errors: true,
            },
        )
        .await;
        // The wrapper dot-sources this file synchronously, so the script is no
        // longer needed once capture returns. Cleanup must outlive `signal`: a
        // cancelled token made both removes no-ops and left the caller's script
        // text in the OS temp dir after an abort. Run it before propagating an
        // execution error so that path cannot leak the script either.
        remove_staged_script(&self.env, &staged_dir).await;
        let capture = outcome.map_err(|e| AgentError::Tool(e.to_string()))?;
        // Reuse the bash terminal-output construction: a truncated tail must
        // carry the same continuation notice and structured details instead
        // of being returned as if it were the whole output.
        capture_result(&capture)
    }
}

/// Remove the temp directory created for one staged script. Cancellation is
/// deliberately not forwarded: cleanup runs after the child exits (or aborts)
/// and the directory belongs to this tool, not to the caller's signal.
async fn remove_staged_script(env: &Arc<dyn ExecutionEnv>, dir: &Path) {
    let _ = env.remove(&dir.to_string_lossy(), true, true, None).await;
}

/// Terminal result for one capture. Split out from `execute` so the
/// truncation/epilogue paths are testable without a live PowerShell.
fn capture_result(capture: &ShellCaptureResult) -> Result<AgentToolResult, AgentError> {
    let (mut output, details) = build_shell_output(capture);
    let (status, kind) = if capture.cancelled {
        (
            "PowerShell command aborted".into(),
            BashFailureKind::Cancelled,
        )
    } else if let Some(error) = &capture.execution_error {
        let kind = if error.code == ExecutionErrorCode::Timeout {
            BashFailureKind::Timeout
        } else {
            BashFailureKind::ToolFailed
        };
        (error.to_string(), kind)
    } else if let Some(code) = capture.exit_code.filter(|code| *code != 0) {
        (
            format!("PowerShell exited with code {code}"),
            BashFailureKind::CommandFailed,
        )
    } else {
        if output.trim().is_empty() {
            output = "(no output)".into();
        }
        return Ok(shell_result(output, details));
    };
    if !output.trim().is_empty() {
        output.push_str("\n\n");
        output.push_str(&status);
    } else {
        output = status;
    }
    Err(shell_failure(output, kind, details))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ExecutionError;
    use rpi_agent::types::TextContentOrImage;

    fn truncated_capture() -> ShellCaptureResult {
        let big = format!("{}\nlast line\n", "x".repeat(60 * 1024));
        let truncation =
            crate::truncate::truncate_tail(&big, crate::truncate::TruncationOptions::default());
        assert!(truncation.truncated, "fixture must truncate");
        ShellCaptureResult {
            output: truncation.content.clone(),
            truncation,
            full_output_path: Some(PathBuf::from("C:/temp/pwsh.log")),
            last_line_bytes: "last line".len(),
            exit_code: Some(0),
            cancelled: false,
            truncated: true,
            execution_error: None,
        }
    }

    #[test]
    fn truncated_capture_keeps_notice_and_details() {
        let result = capture_result(&truncated_capture()).expect("clean exit is a success result");
        let text = match result.content.first() {
            Some(TextContentOrImage::Text(text)) => text.text.clone(),
            other => panic!("expected one text block, got {other:?}"),
        };
        assert!(text.contains("[Showing"), "notice missing: {text}");
        assert!(text.contains("Full output: C:/temp/pwsh.log"));
        assert_eq!(result.details["full_output_path"], "C:/temp/pwsh.log");
        assert_eq!(result.details["truncation"]["truncated"], true);
        assert_eq!(result.details["exit_code"], 0);
    }

    #[test]
    fn truncated_failures_keep_output_and_structured_details() {
        for (exit_code, cancelled, execution_error, kind, status) in [
            (
                Some(7),
                false,
                None,
                "command_failed",
                "PowerShell exited with code 7",
            ),
            (None, true, None, "cancelled", "PowerShell command aborted"),
            (
                None,
                false,
                Some(ExecutionError::timeout(2)),
                "timeout",
                "command timed out after 2s",
            ),
            (
                None,
                false,
                Some(ExecutionError::new(
                    ExecutionErrorCode::Unknown,
                    "shell disconnected",
                )),
                "tool_failed",
                "shell disconnected",
            ),
        ] {
            let capture = ShellCaptureResult {
                exit_code,
                cancelled,
                execution_error,
                ..truncated_capture()
            };
            let Err(AgentError::StructuredTool(result)) = capture_result(&capture) else {
                panic!("expected structured {kind} error");
            };
            let Some(TextContentOrImage::Text(text)) = result.content.first() else {
                panic!("expected captured text for {kind}");
            };
            assert!(text.text.contains("last line"));
            assert!(text.text.contains("Full output: C:/temp/pwsh.log"));
            assert!(text.text.ends_with(status));
            assert_eq!(result.details["truncation"]["truncated"], true);
            assert_eq!(result.details["full_output_path"], "C:/temp/pwsh.log");
            assert_eq!(result.details["failure_kind"], kind);
            assert_eq!(
                result
                    .details
                    .get("exit_code")
                    .and_then(serde_json::Value::as_i64),
                exit_code.map(i64::from)
            );
        }
    }

    /// Untruncated captures stay byte-identical and carry no truncation keys.
    #[test]
    fn untruncated_capture_is_unchanged() {
        let truncation = crate::truncate::truncate_tail(
            "plain output\n",
            crate::truncate::TruncationOptions::default(),
        );
        let capture = ShellCaptureResult {
            output: truncation.content.clone(),
            truncation,
            full_output_path: None,
            last_line_bytes: 0,
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            execution_error: None,
        };
        let result = capture_result(&capture).expect("clean exit is a success result");
        let text = match result.content.first() {
            Some(TextContentOrImage::Text(text)) => text.text.clone(),
            other => panic!("expected one text block, got {other:?}"),
        };
        assert_eq!(text, "plain output\n");
        assert!(result.details.get("truncation").is_none());
        assert!(result.details.get("full_output_path").is_none());
    }

    fn touch(dir: &std::path::Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let file = dir.join(name);
        std::fs::write(&file, b"").unwrap();
        file
    }

    /// Regression for fork issue #14 PR-A: a PATH-installed pwsh 7 (scoop,
    /// winget, user install) wins over the fixed ProgramFiles location and the
    /// 5.1 fallback. Before this change only ProgramFiles was consulted.
    #[test]
    fn review_issue14_path_pwsh_wins_over_fixed_location_and_51_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let on_path = tmp.path().join("scoop").join("shims");
        let pwsh = touch(&on_path, "pwsh.exe");
        let program_files = tmp.path().join("pf");
        let fixed = touch(&program_files.join("PowerShell").join("7"), "pwsh.exe");
        let path = on_path.to_string_lossy().into_owned();
        let pf = program_files.to_string_lossy().into_owned();
        assert_eq!(
            resolve_powershell_program(None, Some(&pf), Some(&path)),
            pwsh
        );
        // Without a PATH hit the fixed install still beats 5.1.
        assert_eq!(resolve_powershell_program(None, Some(&pf), None), fixed);
        // An empty PATH still falls through to the fixed install when present.
        assert_eq!(resolve_powershell_program(None, Some(&pf), Some("")), fixed);
        // With neither a PATH hit nor a fixed install, 5.1 remains
        // (resolved by CreateProcess). A stale ProgramFiles path must not be
        // treated as a hit.
        let missing_pf = tmp.path().join("no-such-program-files");
        assert_eq!(
            resolve_powershell_program(None, Some(&missing_pf.to_string_lossy()), None),
            PathBuf::from("powershell.exe")
        );
        assert_eq!(
            resolve_powershell_program(None, None, None),
            PathBuf::from("powershell.exe")
        );
    }

    /// Regression for #622: the encoding fix only reaches a host that resolves
    /// Windows PowerShell 5.1, and CI resolves `pwsh` 7 first. The override
    /// lets the encoded-command test pin 5.1 on those hosts.
    #[test]
    fn program_override_wins_over_path_and_fixed_install() {
        let pinned = PathBuf::from("C:\\Program Files\\WindowsPowerShell\\v1.0\\powershell.exe");
        assert_eq!(
            resolve_powershell_program(
                Some(&pinned.to_string_lossy()),
                Some("C:\\PF"),
                Some("C:\\bin")
            ),
            pinned
        );
        // Blank overrides are not a pin: resolution keeps its normal order.
        assert_eq!(
            resolve_powershell_program(Some("   "), Some("C:\\PF"), Some("C:\\bin")),
            PathBuf::from("powershell.exe")
        );
    }

    /// A directory that merely exists but has no pwsh.exe must not be chosen.
    #[test]
    fn review_issue14_empty_path_entries_do_not_shadow_powershell() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let path = empty.to_string_lossy().into_owned();
        assert_eq!(
            resolve_powershell_program(None, Some(&path), None),
            PathBuf::from("powershell.exe")
        );
    }
}

#[cfg(test)]
mod review_probes {
    use super::*;

    /// The reviewer's P2 cases: both scripts are valid standalone PowerShell,
    /// and both MUST reach pwsh byte-identical (no prefix glued in front).
    /// `using` must be the first statement; `param` must be the first
    /// executable token in a script block. A `& script-file` wrapper keeps the
    /// original script in its own file, so its top-level syntax is preserved.
    const REVIEW_USING_SCRIPT: &str =
        "using namespace System.Text\n[StringBuilder]::new().GetType().Name\n";
    const REVIEW_PARAM_SCRIPT: &str = "param([string]$Name='ok')\nWrite-Output $Name\n";

    fn wrapper_for(script_path: &str) -> String {
        build_wrapper_command(script_path)
    }

    #[test]
    fn review270_wrapper_never_touches_the_user_script_text() {
        for script in [REVIEW_USING_SCRIPT, REVIEW_PARAM_SCRIPT] {
            let wrapper = wrapper_for("C:\\temp\\x.ps1");
            assert!(
                !wrapper.contains(script.trim_end()),
                "the user script must not be inlined into the wrapper: {wrapper}"
            );
        }
    }

    #[test]
    fn review270_wrapper_sets_progress_preference_then_dot_sources_the_file() {
        let wrapper = wrapper_for("C:\\temp\\x.ps1");
        assert!(
            wrapper.starts_with("$ProgressPreference='SilentlyContinue';"),
            "the preference must still be set first: {wrapper}"
        );
        assert!(
            wrapper.contains(". 'C:\\temp\\x.ps1'"),
            "the wrapper must dot-source the staged script: {wrapper}"
        );
    }

    #[test]
    fn console_encoding_wrapper_requests_utf8_before_the_script_runs() {
        // Windows PowerShell 5.1 encodes its own text with the console code
        // page, so characters outside it are already `?` before the pipe.
        let wrapper = wrapper_for("C:\\temp\\x.ps1");
        let encoding = wrapper
            .find("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8")
            .unwrap_or_else(|| panic!("the wrapper must request UTF-8 output: {wrapper}"));
        let script = wrapper
            .find(". 'C:\\temp\\x.ps1'")
            .expect("the wrapper must dot-source the staged script");
        assert!(
            encoding < script,
            "UTF-8 must be requested before the script runs: {wrapper}"
        );
    }

    #[test]
    fn review270_wrapper_quotes_the_path_for_the_single_quote_edge() {
        // A temp path containing a single quote must still parse: PS escapes
        // it by doubling inside a single-quoted string.
        let wrapper = wrapper_for("C:\\temp\\it's\\x.ps1");
        assert!(
            wrapper.contains(". 'C:\\temp\\it''s\\x.ps1'"),
            "single quotes in the staged path must be doubled: {wrapper}"
        );
    }

    #[test]
    fn review270_user_script_is_written_verbatim_with_utf8_bom() {
        // The staged file carries the caller's bytes 1:1 plus a UTF-8 BOM so
        // Windows PowerShell 5.1 reads non-ASCII correctly without BOM sniffing.
        // The exit-status suffix follows the caller's script; it never precedes
        // it, so `using`/`param` stay the first statement.
        let mut staged = build_staged_script(REVIEW_USING_SCRIPT);
        assert!(staged.starts_with(b"\xEF\xBB\xBF"), "BOM required for 5.1");
        assert!(staged[3..].starts_with(REVIEW_USING_SCRIPT.as_bytes()));
        assert!(staged.ends_with(EXIT_STATUS_SUFFIX.as_bytes()));
        staged = build_staged_script(REVIEW_PARAM_SCRIPT);
        assert!(staged[3..].starts_with(REVIEW_PARAM_SCRIPT.as_bytes()));
        assert!(staged.ends_with(EXIT_STATUS_SUFFIX.as_bytes()));
    }

    #[test]
    fn exit_status_suffix_is_guarded_and_skipped_after_a_backtick() {
        // The lone `;` line turns an unfinished last statement into a parse
        // error instead of letting it continue into `if ($?)`.
        assert!(EXIT_STATUS_SUFFIX.starts_with("\n;\n"));
        // A trailing backtick continues the caller's last line into the
        // suffix, so that script must stay unchanged.
        let staged = build_staged_script("Write-Output ok `");
        assert_eq!(&staged[3..], b"Write-Output ok `");
    }

    #[test]
    fn review270_encoded_wrapper_decodes_to_the_expected_wrapper() {
        let wrapper = wrapper_for("C:\\temp\\x.ps1");
        let utf16: Vec<u8> = wrapper.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = STANDARD.encode(utf16);
        let bytes = STANDARD.decode(&encoded).unwrap();
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), wrapper);
    }

    /// The exact two scripts from the review, plus the exact old prefix, are
    /// kept as a permanent offline regression input. This probe models the
    /// whole command chain: the encoded command contains only the wrapper, and
    /// the staged file contains only the caller's bytes. A real PowerShell
    /// parser check is not possible on this Linux host (declared in the PR
    /// reply); this establishes the syntactic precondition instead.
    #[test]
    fn review270_encoded_command_carries_no_statement_before_using_or_param() {
        let old_prefix = "$ProgressPreference='SilentlyContinue'; ";
        for script in [REVIEW_USING_SCRIPT, REVIEW_PARAM_SCRIPT] {
            let staged = build_staged_script(script);
            let wrapper = wrapper_for("C:\\temp\\rpi-ps-x.ps1");
            let encoded = STANDARD.encode(
                wrapper
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<u8>>(),
            );
            let decoded = STANDARD.decode(&encoded).unwrap();
            let units: Vec<u16> = decoded
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let wire = String::from_utf16(&units).unwrap();
            assert!(
                !wire.contains(script.trim_end()),
                "the caller's script must not be inlined into -EncodedCommand: {wire}"
            );
            assert!(
                !wire.contains(&format!("{old_prefix}{}", script.trim_end())),
                "the old prefix+script concatenation must be gone: {wire}"
            );
            assert!(staged[3..].starts_with(script.as_bytes()));
            assert!(staged.ends_with(EXIT_STATUS_SUFFIX.as_bytes()));
        }
    }
}
