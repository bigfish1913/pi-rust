//! Exercise the early CLI dispatch with isolated settings and only loopback HTTP.
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn install(profile: &std::path::Path, manifest: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rpi"));
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "RPI_OFFLINE",
        "REQUEST_METHOD",
    ] {
        command.env_remove(key).env_remove(key.to_ascii_lowercase());
    }
    command
        .current_dir(profile)
        .env("RPI_CODING_AGENT_DIR", profile)
        .args(["install", "demo", "--manifest", manifest])
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn install_uses_global_proxy_respects_overrides_and_redacts_denials() {
    let profile = tempfile::tempdir().unwrap();
    let global = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let explicit = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = |server: &TcpListener| format!("http://{}", server.local_addr().unwrap());
    std::fs::write(
        profile.path().join("settings.json"),
        serde_json::json!({"httpProxy":url(&global)}).to_string(),
    )
    .unwrap();
    let project = profile.path().join(".rpi");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("settings.json"),
        r#"{"httpProxy":"http://127.0.0.1:1"}"#,
    )
    .unwrap();
    let manifest = format!("{}/release.json", url(&origin));
    for (server, setting) in [
        (&global, None),
        (&explicit, Some(("HTTP_PROXY", url(&explicit)))),
        (&origin, Some(("NO_PROXY", "127.0.0.1".to_owned()))),
    ] {
        let mut command = install(profile.path(), &manifest);
        if let Some((key, value)) = setting {
            command.env(key, value);
        }
        let serve = async {
            let (stream, _) = server.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let reply = b"HTTP/1.1 403 Forbidden\r\nRetry-After: 30\r\n\
                X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: hidden-value\r\n\
                Content-Length: 11\r\n\r\nhidden-body";
            stream.get_mut().write_all(reply).await.unwrap();
        };
        let ((), result) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(serve, command.output())
        })
        .await
        .unwrap();
        let output = result.unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        for text in [
            "Agent package manifest",
            "403 Forbidden from 127.0.0.1",
            "retry-after=30",
            "x-ratelimit-remaining=0",
            "httpProxy",
        ] {
            assert!(error.contains(text), "{error}");
        }
        assert!(!error.contains("hidden-"), "{error}");
    }
}

#[tokio::test]
async fn invalid_https_proxy_stops_before_contacting_the_origin() {
    let profile = tempfile::tempdir().unwrap();
    let mut command = install(profile.path(), "https://127.0.0.1:1/release.json");
    let result = command
        .env("HTTPS_PROXY", "http://private-marker@[")
        .output()
        .await
        .unwrap();
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(!result.status.success());
    assert!(error.contains("invalid HTTPS download proxy"), "{error}");
    assert!(!error.contains("private-marker"));
}
