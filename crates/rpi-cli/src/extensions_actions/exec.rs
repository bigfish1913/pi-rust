use super::HarnessActionHost;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    command: PathBuf,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_ms: Option<u64>,
}

const STREAM_LIMIT: usize = 1024 * 1024;

pub(super) async fn run(
    host: &HarnessActionHost,
    args: Value,
    cancel: CancellationToken,
) -> Result<Value, String> {
    let request: Request = serde_json::from_value(args).map_err(|_| "invalid exec request")?;
    let exe = &request.command;
    if !exe.is_absolute()
        || exe.canonicalize().ok().as_ref() != Some(exe)
        || !exe.is_file()
        || request.args.len() > 128
        || request
            .args
            .iter()
            .any(|a| a.len() > 4096 || a.contains('\0'))
    {
        return Err("invalid executable or arguments".into());
    }
    #[cfg(windows)]
    if !exe
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(std::ffi::OsStr::new("exe")))
    {
        return Err("exec requires a native executable".into());
    }
    let root = host.cwd.canonicalize().map_err(|_| "project unavailable")?;
    let cwd = root
        .join(request.cwd.unwrap_or_default())
        .canonicalize()
        .map_err(|_| "working directory unavailable")?;
    if !cwd.is_dir() || !cwd.starts_with(&root) {
        return Err("exec cwd must stay inside the project".into());
    }
    let timeout = request.timeout_ms.unwrap_or(30_000);
    if !(1..=120_000).contains(&timeout) {
        return Err("exec timeoutMs must be 1..120000".into());
    }
    let harness = host.harness()?;
    let binding = harness.session().binding_id();
    // The policy gets an unambiguous quoted display plus the original argv.
    // The display string is never evaluated by a shell.
    let display = std::iter::once(exe.to_str().ok_or("invalid executable")?)
        .chain(request.args.iter().map(String::as_str))
        .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ");
    let approval = json!({"command":display,"program":exe,"args":request.args,"cwd":cwd,"timeoutMs":timeout,"source":"plugin"});
    harness
        .approve_plugin_exec(approval, cancel.clone())
        .await?;
    if cancel.is_cancelled()
        || harness.session().binding_id() != binding
        || exe.canonicalize().ok().as_ref() != Some(exe)
        || cwd.canonicalize().ok().as_ref() != Some(&cwd)
    {
        return Err("exec approval expired".into());
    }
    let env = rpi_tools::OsExecutionEnv::with_cwd(cwd);
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let run = env.exec_program_streamed(
        request.command,
        request.args,
        Duration::from_millis(timeout),
        &cancel,
        tx,
    );
    let drain = async {
        let mut streams = [String::new(), String::new()];
        let mut exceeded = false;
        while let Some((stderr, chunk)) = rx.recv().await {
            let stream = &mut streams[usize::from(stderr)];
            if stream.len() + chunk.len() > STREAM_LIMIT {
                exceeded = true;
                cancel.cancel();
            } else if !exceeded {
                stream.push_str(&chunk);
            }
        }
        (streams, exceeded)
    };
    let (status, ([stdout, stderr], exceeded)) = tokio::join!(run, drain);
    if exceeded {
        return Err("exec output exceeds 1 MiB per stream".into());
    }
    let code = status.map_err(|err| err.to_string())?;
    if cancel.is_cancelled() || harness.session().binding_id() != binding {
        return Err("exec binding expired".into());
    }
    Ok(json!({"stdout":stdout,"stderr":stderr,"exitCode":code,"code":code,"killed":code<0}))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rpi_ai::providers::faux::{FauxProvider, FauxScript};
    use rpi_harness::{agent_harness::AgentHarness, types::AgentHarnessOptions};
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_program_deadline_output_budget_and_cancellation_are_enforced() {
        let root = tempfile::tempdir().unwrap();
        let (host, cell) = HarnessActionHost::new_empty(
            vec![],
            root.path().into(),
            tokio::runtime::Handle::current(),
            Default::default(),
            Default::default(),
        );
        let provider = FauxProvider::new(FauxScript::new());
        let harness = AgentHarness::create(AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            ..Default::default()
        })
        .await
        .unwrap();
        HarnessActionHost::set_harness(&cell, Arc::new(harness.clone()));
        let command = std::fs::canonicalize("/bin/sh").unwrap();
        let request =
            |script: &str, ms: u64| json!({"command":command,"args":["-c",script],"timeoutMs":ms});
        let cancelled = CancellationToken::new();
        let child = cancelled.clone();
        let task = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            child.cancel()
        };
        let (cancelled, ()) = tokio::join!(
            run(&host, request("exec /bin/sleep 12", 6000), cancelled),
            task
        );
        assert!(cancelled.unwrap_err().contains("abort"));
        assert!(run(
            &host,
            request("exec /bin/sleep 12", 50),
            CancellationToken::new()
        )
        .await
        .unwrap_err()
        .contains("timeout"));
        for redirect in ["", ">&2"] {
            let cmd = format!("/usr/bin/head -c 1048577 /dev/zero {redirect}");
            let result = run(&host, request(&cmd, 5000), CancellationToken::new()).await;
            assert!(result.unwrap_err().contains("1 MiB"));
        }
        for ms in [0, 120001] {
            assert!(run(&host, request("exit 0", ms), CancellationToken::new())
                .await
                .is_err());
        }
        let mut invalid = request("exit 0", 5000);
        invalid["env"] = json!({"FOO":"bar"});
        assert!(run(&host, invalid, CancellationToken::new()).await.is_err());
    }
}
