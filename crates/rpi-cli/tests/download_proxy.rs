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

fn url(listener: &TcpListener) -> String {
    format!("http://{}", listener.local_addr().unwrap())
}

async fn request(stream: tokio::net::TcpStream, reply: &[u8]) -> String {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    let first = line.clone();
    while line != "\r\n" {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
    }
    stream.get_mut().write_all(reply).await.unwrap();
    first
}

#[tokio::test]
async fn loopback_and_redirects_stay_local_and_redact_denials() {
    let profile = tempfile::tempdir().unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::fs::write(
        profile.path().join("settings.json"),
        serde_json::json!({"httpProxy":url(&proxy)}).to_string(),
    )
    .unwrap();
    let manifest = format!("{}/release.json", url(&origin));
    for key in [None, Some("HTTP_PROXY"), Some("ALL_PROXY")] {
        let mut command = install(profile.path(), &manifest);
        if let Some(key) = key {
            command.env(key, url(&proxy));
        }
        let serve = async {
            let redirect = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://localhost:{}/index?sig=hidden-signature\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n",
                origin.local_addr().unwrap().port()
            );
            let reply = b"HTTP/1.1 403 Forbidden\r\nRetry-After: 30\r\n\
                X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: hidden-value\r\n\
                Content-Length: 11\r\n\r\nhidden-body";
            for (path, body) in [
                ("/release.json", redirect.as_bytes()),
                ("/index?sig=hidden-signature", reply.as_slice()),
            ] {
                let (socket, _) = origin.accept().await.unwrap();
                let line = request(socket, body).await;
                assert!(line.starts_with(&format!("GET {path} ")), "{line}");
            }
        };
        let output = tokio::select! {
            _ = proxy.accept() => panic!("loopback reached the proxy"),
            result = tokio::time::timeout(Duration::from_secs(10), async {tokio::join!(serve, command.output())}) => result.unwrap().1.unwrap(),
        };
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        for text in [
            "Agent package manifest",
            "403 Forbidden from localhost",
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
async fn remote_downloads_use_only_proxy_settings_and_respect_environment_precedence() {
    let profile = tempfile::tempdir().unwrap();
    let global = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let explicit = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let project = profile.path().join(".rpi");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("settings.json"),
        r#"{"httpProxy":"http://127.0.0.1:1"}"#,
    )
    .unwrap();
    for (settings, key, server) in [
        (
            format!(
                "{{\n// global\n\"httpProxy\":\"{}\",\"quietStartup\":\"invalid\"}}",
                url(&global)
            ),
            None,
            &global,
        ),
        (
            serde_json::json!({"httpProxy":url(&global)}).to_string(),
            Some("HTTPS_PROXY"),
            &explicit,
        ),
        ("{".into(), Some("ALL_PROXY"), &explicit),
    ] {
        std::fs::write(profile.path().join("settings.json"), settings).unwrap();
        let mut command = install(profile.path(), "https://release.invalid/release.json");
        if let Some(key) = key {
            command.env(key, url(&explicit));
        }
        let mut attempts = 0;
        let serve = async {
            loop {
                let (socket, _) = server.accept().await.unwrap();
                let line = request(
                    socket,
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
                assert!(line.starts_with("CONNECT release.invalid:443 "), "{line}");
                attempts += 1;
            }
        };
        let output = tokio::select! {
            _ = serve => unreachable!(),
            result = tokio::time::timeout(Duration::from_secs(10), command.output()) => result.unwrap().unwrap(),
        };
        assert!(!output.status.success());
        assert!(attempts > 0, "{}", String::from_utf8_lossy(&output.stderr));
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

#[tokio::test]
async fn malformed_global_proxy_fails_closed_without_an_override() {
    let profile = tempfile::tempdir().unwrap();
    for invalid in [
        "{",
        r#"{"httpProxy":42}"#,
        r#"{"httpProxy":"http://private-marker@["}"#,
    ] {
        std::fs::write(profile.path().join("settings.json"), invalid).unwrap();
        let result = install(profile.path(), "https://127.0.0.1:1/release.json")
            .output()
            .await
            .unwrap();
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(!result.status.success());
        assert!(error.contains("download proxy"), "{error}");
        assert!(!error.contains("private-marker"));
    }
}

#[tokio::test]
async fn https_loopback_and_user_bypass_never_open_proxy_tunnels() {
    let profile = tempfile::tempdir().unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // Port zero cannot serve a release. No public address can be contacted.
    for host in ["127.0.0.1", "127.0.0.2", "[::1]", "localhost"] {
        let mut command = install(profile.path(), &format!("https://{host}:0/release.json"));
        command
            .env("HTTPS_PROXY", url(&proxy))
            .env("no_proxy", "private.invalid");
        let output = tokio::select! {
            _ = proxy.accept() => panic!("unexpected proxy tunnel for {host}"),
            result = tokio::time::timeout(Duration::from_secs(12), command.output()) => result.unwrap().unwrap(),
        };
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Agent package manifest"));
    }
}
