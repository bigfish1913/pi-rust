//! Exercise two simultaneous native sessions through one actual Host process.
#![cfg(unix)]

#[path = "support/resource_fixture.rs"]
mod resource_fixture;

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

struct Client(BufReader<UnixStream>);

impl Client {
    async fn open(socket: &Path, workspace: &Path) -> (Self, Value) {
        let (mut client, opened) = Self::handshake(socket, workspace).await;
        assert_eq!(opened["type"], "opened", "{opened}");
        client.until(|frame| frame["type"] == "ready").await;
        (client, opened)
    }

    async fn handshake(socket: &Path, workspace: &Path) -> (Self, Value) {
        let mut client = Self::connect(socket).await;
        client
            .send(json!({"version": 1, "workspace": workspace}))
            .await;
        let opened = client.next().await;
        (client, opened)
    }

    async fn connect(socket: &Path) -> Self {
        let stream = loop {
            match UnixStream::connect(socket).await {
                Ok(stream) => break stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("could not connect to test Host: {error}"),
            }
        };
        Self(BufReader::new(stream))
    }

    async fn send(&mut self, frame: Value) {
        let line = format!("{frame}\n");
        self.0.get_mut().write_all(line.as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(
            self.0.read_line(&mut line).await.unwrap(),
            0,
            "Host disconnected"
        );
        serde_json::from_str(&line).unwrap()
    }

    async fn until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        loop {
            let frame = self.next().await;
            if predicate(&frame) {
                return frame;
            }
        }
    }

    async fn history(&mut self) -> String {
        self.send(json!({"type":"get_messages", "id":"history"}))
            .await;
        self.until(|frame| frame["type"] == "response" && frame["id"] == "history")
            .await
            .to_string()
    }
}

async fn provider_request(socket: &mut TcpStream) -> String {
    let mut reader = BufReader::new(socket);
    let mut body_size = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                body_size = Some(value.trim().parse().unwrap());
            }
        }
    }
    let mut body = vec![0; body_size.unwrap()];
    reader.read_exact(&mut body).await.unwrap();
    String::from_utf8(body).unwrap()
}

async fn chunk(socket: &mut TcpStream, data: &str) {
    let frame = format!("{:x}\r\n{data}\r\n", data.len());
    socket.write_all(frame.as_bytes()).await.unwrap();
}

fn write_fixture(agent: &Path, address: std::net::SocketAddr) {
    std::fs::write(
        agent.join("settings.json"),
        // Keep startup release notes from pushing the tool list off the test terminal.
        json!({
            "defaultProvider": "fixture",
            "defaultModel": "fixture",
            "lastRpiChangelogVersion": rpi_cli::VERSION,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(agent.join("models.json"), json!({"providers":{"fixture":{
        "api":"openai-completions", "baseUrl":format!("http://{address}/v1"), "apiKey":"fixture-only",
        "models":[{"id":"fixture", "contextWindow":32768, "maxTokens":256}]
    }}}).to_string()).unwrap();
}

fn spawn_daemon(
    root: &Path,
    agent: &Path,
    area: Option<&str>,
    sessions: &Path,
) -> tokio::process::Child {
    Command::new(env!("CARGO_BIN_EXE_rpi"))
        .arg("__rpi_local_host")
        .args(area)
        .current_dir(root)
        .env("HOME", root)
        .env("RPI_CODING_AGENT_DIR", agent)
        .env_remove("RPI_EXTENSIONS_DIR")
        .env("RPI_OFFLINE", "1")
        .env("RPI_CODING_AGENT_SESSION_DIR", sessions)
        .env(
            "RPI_PLUGIN_STUB_REGISTRATION_LOG",
            root.join("registrations.log"),
        )
        .env("RPI_PLUGIN_STUB_REQUIRE_FRESH_IMAGE", "1")
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn probe() {
    let root = tempfile::Builder::new()
        .prefix("rh-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    let alpha_workspace = root.path().join("project-alpha");
    let beta_workspace = root.path().join("project-beta");
    for directory in [&agent, &alpha_workspace, &beta_workspace] {
        std::fs::create_dir(directory).unwrap();
    }
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = provider.local_addr().unwrap();
    write_fixture(&agent, address);

    let mut daemon = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));

    let socket = agent.join("local-host-v1/rpc.sock");
    let ((mut a, a_opened), (mut b, b_opened)) = tokio::join!(
        Client::open(&socket, &alpha_workspace),
        Client::open(&socket, &beta_workspace),
    );
    assert_eq!(a_opened["host_pid"].as_u64(), daemon.id().map(u64::from));
    assert_eq!(a_opened["host_pid"], b_opened["host_pid"]);
    for key in ["session_id", "agent_id"] {
        assert!(a_opened[key].is_string() && b_opened[key].is_string());
        assert_ne!(a_opened[key], b_opened[key]);
    }

    let (b_release, b_gate) = oneshot::channel();
    let serve = tokio::spawn(async move {
        let (mut first, _) = provider.accept().await.unwrap();
        let (mut second, _) = provider.accept().await.unwrap();
        let (first_body, second_body) =
            tokio::join!(provider_request(&mut first), provider_request(&mut second));
        let (mut a, mut b, alpha, beta) = if first_body.contains("prompt-alpha") {
            (first, second, first_body, second_body)
        } else {
            (second, first, second_body, first_body)
        };
        assert!(alpha.contains("prompt-alpha") && beta.contains("prompt-beta"));
        assert!(alpha.contains("project-alpha") && !alpha.contains("project-beta"));
        assert!(beta.contains("project-beta") && !beta.contains("project-alpha"));
        let headers = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        a.write_all(headers).await.unwrap();
        b.write_all(headers).await.unwrap();
        for (tag, socket) in [("alpha", &mut a), ("beta", &mut b)] {
            // Exceed the provider's batching threshold before waiting at the gate.
            let event = json!({"choices":[{"index":0,"delta":{
                "content":format!("{tag}-live {}", "text ".repeat(24))
            },"finish_reason":null}]});
            chunk(socket, &format!("data: {event}\n\n")).await;
        }
        b_gate.await.unwrap();
        chunk(&mut b, "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" beta-finished\"},\"finish_reason\":\"stop\"}]}\n\n").await;
        chunk(&mut b, "data: [DONE]\n\n").await;
        b.write_all(b"0\r\n\r\n").await.unwrap();

        let (mut resumed, _) = provider.accept().await.unwrap();
        let body = provider_request(&mut resumed).await;
        assert!(body.contains("project-beta") && !body.contains("project-alpha"));
        complete(&mut resumed).await;
    });

    let prompt =
        |name: &str| json!({"type":"prompt", "id":name, "content":format!("prompt-{name}")});
    tokio::join!(a.send(prompt("alpha")), b.send(prompt("beta")));
    let live =
        |frame: &Value| frame["type"] == "message_update" && frame["eventType"] == "text_delta";
    let (alpha, beta) = tokio::join!(a.until(live), b.until(live));
    assert!(alpha.to_string().contains("alpha-live"), "{alpha}");
    assert!(beta.to_string().contains("beta-live"), "{beta}");

    a.send(json!({"type":"abort", "id":"cancel-alpha"})).await;
    let settled = |frame: &Value| frame["type"] == "agent_settled";
    let aborted = a.until(settled).await;
    assert_eq!(aborted["aborted"], true, "{aborted}");
    let alpha_history = a.history().await;
    assert!(alpha_history.contains("prompt-alpha") && !alpha_history.contains("prompt-beta"));
    drop(a);

    b_release.send(()).unwrap();
    let completed = b.until(settled).await;
    assert_eq!(completed["outcome"], "completed", "{completed}");
    let beta_history = b.history().await;
    assert!(
        beta_history.contains("beta-finished") && !beta_history.contains("prompt-alpha"),
        "{beta_history}"
    );
    b.0.get_mut().shutdown().await.unwrap();
    let mut final_frames = String::new();
    b.0.read_to_string(&mut final_frames).await.unwrap();
    drop(b);

    // Reconnect from alpha, but retain the workspace recorded in beta.
    let mut reopened = Client::connect(&socket).await;
    reopened
        .send(json!({"version": 1, "workspace": alpha_workspace, "rpc": {
            "session_id": b_opened["session_id"], "no_session": false, "native_durable": false,
            "snapshots": true, "permission_gate": false, "bypass": false
        }}))
        .await;
    let reply = reopened.next().await;
    assert_eq!(reply["type"], "opened", "{reply}");
    assert_eq!(reply["host_pid"], b_opened["host_pid"]);
    assert_eq!(reply["session_id"], b_opened["session_id"]);
    reopened.until(|frame| frame["type"] == "ready").await;
    assert_eq!(reopened.history().await, beta_history);
    reopened.send(prompt("resumed")).await;
    assert_eq!(reopened.until(settled).await["outcome"], "completed");
    serve.await.unwrap();
    drop(reopened);
    daemon.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn one_host_runs_independent_concurrent_sessions() {
    timeout(Duration::from_secs(45), probe())
        .await
        .expect("shared Host probe timed out");
}

#[tokio::test]
async fn local_host_opens_sessions_after_the_installed_binary_is_replaced() {
    let root = tempfile::Builder::new()
        .prefix("rh-bin-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    let workspace = root.path().join("project");
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());

    let executable = root.path().join("rpi");
    std::fs::copy(env!("CARGO_BIN_EXE_rpi"), &executable).unwrap();
    let replacement = root.path().join("replacement-rpi");
    // New sessions must not re-exec the installed binary.
    std::fs::write(&replacement, "#!/bin/sh\nexit 2\n").unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut command = Command::new(&executable);
    command
        .arg("__rpi_local_host")
        .current_dir(root.path())
        .env("HOME", root.path())
        .env("RPI_CODING_AGENT_DIR", &agent)
        .env("RPI_CODING_AGENT_SESSION_DIR", root.path().join("sessions"))
        .env("RPI_OFFLINE", "1")
        .env_remove("RPI_EXTENSIONS_DIR")
        .kill_on_drop(true);
    let mut result = command.spawn();
    // Parallel tests can briefly inherit the copy's writable descriptor
    // across fork before exec closes it, even after std::fs::copy returns.
    for _ in 0..5 {
        if !matches!(&result, Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ETXTBSY as i32))
        {
            break;
        }
        sleep(Duration::from_millis(10)).await;
        result = command.spawn();
    }
    let mut daemon = result.unwrap();
    let pid = daemon.id().unwrap();
    let socket = agent.join("local-host-v1/rpc.sock");
    timeout(Duration::from_secs(20), async {
        let (mut first, opened) = Client::open(&socket, &workspace).await;
        assert_eq!(opened["host_pid"].as_u64(), Some(u64::from(pid)));
        std::fs::rename(replacement, executable).unwrap();

        let (second, reopened) = Client::open(&socket, &workspace).await;
        assert_eq!(reopened["host_pid"], opened["host_pid"]);
        assert_ne!(reopened["session_id"], opened["session_id"]);
        assert!(first.history().await.contains("\"success\":true"));
        drop((first, second));

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid.try_into().unwrap()),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        assert!(daemon.wait().await.unwrap().success());
    })
    .await
    .expect("local Host did not survive the executable replacement");
}

#[tokio::test]
async fn host_client_reuses_daemon_on_a_102_byte_legacy_socket() {
    let root = tempfile::tempdir().unwrap();
    let mut canonical = root.path().canonicalize().unwrap();
    let suffix = "a/local-host-v1/rpc.sock";
    let _short_root = if canonical.join(suffix).as_os_str().as_bytes().len() > 102 {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        canonical = root.path().canonicalize().unwrap();
        Some(root)
    } else {
        None
    };
    let padding = 102 - canonical.join(suffix).as_os_str().as_bytes().len();
    let agent = canonical.join("a".repeat(padding + 1));
    std::fs::create_dir(&agent).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    write_fixture(&agent, provider.local_addr().unwrap());
    let socket = agent.join("local-host-v1/rpc.sock");
    assert_eq!(socket.as_os_str().as_bytes().len(), 102);
    let sessions = canonical.join("sessions");
    let mut daemon = spawn_daemon(&canonical, &agent, None, &sessions);
    let pid = daemon.id().unwrap();

    timeout(Duration::from_secs(20), async {
        let (existing, opened) = Client::open(&socket, &canonical).await;
        assert_eq!(opened["host_pid"].as_u64(), Some(u64::from(pid)));
        let mut contender = spawn_daemon(&canonical, &agent, None, &sessions);
        assert!(contender.wait().await.unwrap().success());

        let child = Command::new(env!("CARGO_BIN_EXE_rpi"))
            .args(["--host", "--mini", "legacy-socket-prompt"])
            .current_dir(&canonical)
            .env("HOME", &canonical)
            .env("RPI_CODING_AGENT_DIR", &agent)
            .env_remove("RPI_EXTENSIONS_DIR")
            .env("RPI_OFFLINE", "1")
            .env("NO_PROXY", "127.0.0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut stream, _) = provider.accept().await.unwrap();
        assert!(provider_request(&mut stream)
            .await
            .contains("legacy-socket-prompt"));
        complete(&mut stream).await;
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.stdout,
            format!("{}\n", "area response ".repeat(8)).into_bytes()
        );
        drop(existing);

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid.try_into().unwrap()),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        assert!(daemon.wait().await.unwrap().success());
    })
    .await
    .expect("client did not reuse the daemon on the legacy socket");
    assert!(
        !socket.exists(),
        "daemon must remove its socket on shutdown"
    );
}

fn default_host_socket(agent: &Path) -> std::path::PathBuf {
    let directory = agent.canonicalize().unwrap().join("local-host-v1");
    let socket = directory.join("rpc.sock");
    if SocketAddr::from_pathname(&socket).is_ok() {
        socket
    } else {
        short_socket_path(&directory)
    }
}

fn short_socket_path(directory: &Path) -> std::path::PathBuf {
    let digest = Sha256::digest(directory.as_os_str().as_bytes());
    let token: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Path::new("/tmp")
        .join(format!("rpi-host-{}", nix::unistd::geteuid().as_raw()))
        .join(format!("{token}.sock"))
}

#[tokio::test]
async fn long_agent_directory_uses_a_short_host_socket() {
    let root = tempfile::Builder::new()
        .prefix("rh-long-")
        .tempdir_in("/tmp")
        .unwrap();
    let long = root.path().join("d".repeat(80));
    let agent = long.join("agent");
    let workspace = root.path().join("project");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());
    let sessions = root.path().join("sessions");
    let mut daemon = spawn_daemon(root.path(), &agent, None, &sessions);

    let directory = agent.canonicalize().unwrap().join("local-host-v1");
    let local = directory.join("rpc.sock");
    assert!(
        SocketAddr::from_pathname(&local).is_err(),
        "test directory must exceed the Unix socket path limit"
    );
    let socket = short_socket_path(&directory);

    let pid = daemon.id().unwrap();
    timeout(Duration::from_secs(20), async {
        let (mut client, opened) = Client::open(&socket, &workspace).await;
        assert_eq!(opened["host_pid"].as_u64(), Some(u64::from(pid)));
        client.send(json!({"type":"ping", "id":"long-path"})).await;
        let pong = client.until(|frame| frame["id"] == "long-path").await;
        assert_eq!(pong["success"], true, "{pong}");
        drop(client);
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid.try_into().unwrap()),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        assert!(daemon.wait().await.unwrap().success());
    })
    .await
    .expect("long agent directory Host did not serve requests");
    assert!(
        !socket.exists(),
        "daemon must remove its fallback socket on shutdown"
    );
}

#[tokio::test]
async fn exact_rpc_sessions_keep_private_plugin_images() {
    let extension = resource_fixture::Fixture::build().await;
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    std::fs::create_dir(&agent).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());
    std::fs::write(
        root.path().join("resources.json"),
        json!({
            "version": 1,
            "extensions": [extension.library],
            "tools": {"mode": "only", "names": ["echo"]}
        })
        .to_string(),
    )
    .unwrap();
    // spawn_daemon enables the stub's guard against registering the same image twice.
    let mut host = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
    let socket = agent.join("local-host-v1/rpc.sock");
    let open = async || {
        let mut client = Client::connect(&socket).await;
        client
            .send(json!({
                "version": 1, "workspace": root.path(),
                "rpc": {
                    "resource_config": "resources.json", "trust_override": true,
                    "no_session": true, "native_durable": false, "snapshots": true,
                    "permission_gate": false, "bypass": false
                }
            }))
            .await;
        let opened = client.next().await;
        assert_eq!(opened["type"], "opened", "{opened}");
        client.until(|frame| frame["type"] == "ready").await;
        client
    };
    timeout(Duration::from_secs(20), async {
        let mut first = open().await;
        let mut second = open().await;
        for client in [&mut first, &mut second] {
            client.send(json!({"type":"get_state", "id":"tools"})).await;
            let state = client.until(|frame| frame["id"] == "tools").await;
            assert_eq!(state["result"]["activeTools"], json!(["echo"]), "{state}");
        }
        assert_eq!(
            extension
                .assert_registrations(&root.path().join("registrations.log"))
                .lines()
                .count(),
            2
        );
    })
    .await
    .expect("exact RPC sessions failed to open");
    host.kill().await.unwrap();
}

#[tokio::test]
async fn shared_plugin_releases_listeners_per_session_in_the_host() {
    let root = tempfile::Builder::new()
        .prefix("rh-shared-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    let extensions = agent.join("extensions");
    let first_workspace = root.path().join("first project");
    let second_workspace = root.path().join("second project");
    std::fs::create_dir_all(&extensions).unwrap();
    std::fs::create_dir(&first_workspace).unwrap();
    std::fs::create_dir(&second_workspace).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());

    let source = root.path().join("listener.c");
    std::fs::write(
        &source,
        r#"
#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <sys/socket.h>
#include <unistd.h>

typedef int (*register_lifecycle)(void (*)(void *), int (*)(void *), void *);
static int registrations;
void rpi_plugin_shared_sessions_v1(void) {}
static void begin(void *data) {}
static int finish(void *data) { return close((int)(intptr_t)data); }

int rpi_plugin_register(const unsigned char *api) {
    register_lifecycle lifecycle = *(const register_lifecycle *)(api + LIFECYCLE_OFFSET);
    if (!lifecycle) return 1;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return 1;
    struct sockaddr_in address = {0};
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    socklen_t size = sizeof(address);
    if (bind(fd, (const struct sockaddr *)&address, size) || listen(fd, 1)
        || getsockname(fd, (struct sockaddr *)&address, &size)) {
        close(fd);
        return 1;
    }
    if (lifecycle(begin, finish, (void *)(intptr_t)fd)) {
        close(fd);
        return 1;
    }
    FILE *marker = fopen(getenv("RPI_PLUGIN_STUB_REGISTRATION_LOG"), "w");
    if (!marker) return 1;
    fprintf(marker, "%ld %u %d\n", (long)getpid(), ntohs(address.sin_port), ++registrations);
    return fclose(marker);
}
"#,
    )
    .unwrap();
    let (flag, library) = if cfg!(target_os = "macos") {
        ("-dynamiclib", "liblistener.dylib")
    } else {
        ("-shared", "liblistener.so")
    };
    let compiled = Command::new("cc")
        .args([flag, "-fPIC"])
        .arg(format!(
            "-DLIFECYCLE_OFFSET={}",
            std::mem::offset_of!(rpi_plugin_sdk::PluginApi, register_plugin_lifecycle)
        ))
        .arg(&source)
        .arg("-o")
        .arg(extensions.join(library))
        .output()
        .await
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut host = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
    let socket = agent.join("local-host-v1/rpc.sock");
    let host_pid = host.id().unwrap();
    let registration = |count: u32| {
        let log = std::fs::read_to_string(root.path().join("registrations.log")).unwrap();
        let fields: Vec<u32> = log.split_whitespace().map(|s| s.parse().unwrap()).collect();
        assert_eq!(fields[0], host_pid, "plugin must run in the Host");
        assert_eq!(fields[2], count, "shared image must stay loaded");
        ("127.0.0.1", u16::try_from(fields[1]).unwrap())
    };
    timeout(Duration::from_secs(20), async {
        let (mut first, _) = Client::open(&socket, &first_workspace).await;
        let a = registration(1);
        let (mut second, _) = Client::open(&socket, &second_workspace).await;
        let b = registration(2);
        assert_ne!(a, b);
        first.0.get_mut().shutdown().await.unwrap();
        first.0.read_to_end(&mut Vec::new()).await.unwrap();
        std::net::TcpListener::bind(a).expect("finish must release the listener before EOF");
        assert_eq!(
            std::net::TcpListener::bind(b).unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
        assert!(second.history().await.contains("\"success\":true"));
        // A Host shutdown must also retire a session whose client is still connected.
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(host.id().unwrap() as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        second.0.read_to_end(&mut Vec::new()).await.unwrap();
        assert!(host.wait().await.unwrap().success());
        std::net::TcpListener::bind(b).expect("shutdown must release remaining listener");
    })
    .await
    .expect("Host did not retire shared plugin sessions");
}

fn journals(root: &Path) -> Vec<(std::path::PathBuf, String)> {
    let mut found = Vec::new();
    for project in std::fs::read_dir(root).unwrap() {
        let project = project.unwrap().path();
        if !project.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(project).unwrap() {
            let path = file.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy();
            if path.extension().is_some_and(|ext| ext == "jsonl") && !name.contains(".progress.") {
                let journal = std::fs::read_to_string(&path).unwrap();
                found.push((path, journal));
            }
        }
    }
    found
}

async fn complete(socket: &mut TcpStream) {
    let text = "area response ".repeat(8);
    let body = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]});
    sse_reply(socket, body).await;
}

async fn sse_reply(socket: &mut TcpStream, body: Value) {
    let headers = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    socket.write_all(headers).await.unwrap();
    chunk(socket, &format!("data: {body}\n\n")).await;
    chunk(socket, "data: [DONE]\n\n").await;
    socket.write_all(b"0\r\n\r\n").await.unwrap();
}

#[tokio::test]
async fn mini_flags_run_in_the_same_host_and_use_its_capacity() {
    timeout(Duration::from_secs(30), async {
        let root = tempfile::Builder::new().prefix("rh-mini-").tempdir_in("/tmp").unwrap();
        let agent = root.path().join("agent");
        let workspace = root.path().join("project");
        let sessions = root.path().join("sessions");
        for dir in [&agent, &workspace, &sessions] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(workspace.join("context.txt"), "attached context").unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "workspace instructions").unwrap();
        let skill = agent.join("skills/mail");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: mail\ndescription: Mail marker\n---\nMail body").unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_fixture(&agent, provider.local_addr().unwrap());
        std::fs::write(
            agent.join("host.json"),
            json!({"defaultArea":"work", "areas":{"work":{
                "provider":"fixture", "model":"fixture", "tools":["read"], "maxAgents":2
            }}}).to_string(),
        ).unwrap();
        // Mini must resolve through the running area's provider and model.
        std::fs::write(agent.join("settings.json"), "{}").unwrap();
        let mut daemon = spawn_daemon(root.path(), &agent, Some("work"), &sessions);
        let socket = agent.join("local-host-v1/area-work/rpc.sock");
        // Wait for the explicit daemon to own the socket before a CLI can
        // autostart another contender for the same area.
        drop(Client::connect(&socket).await);
        let spawn = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_rpi"))
                .args(args)
                .current_dir(&workspace)
                .env("HOME", root.path())
                .env("RPI_CODING_AGENT_DIR", &agent)
                .env("RPI_OFFLINE", "1")
                .env("NO_PROXY", "127.0.0.1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let mut a = spawn(&["--host", "--mini", "@context.txt", "prompt-alpha"]);
        a.stdin.take().unwrap().write_all(b"piped alpha ").await.unwrap();
        let mut b = spawn(&["--mini", "--host=work", "--tools", "read", "--no-context-files", "--exclude-skills", "mail", "prompt-beta"]);
        drop(b.stdin.take());
        let (mut first, _) = provider.accept().await.unwrap();
        let (mut second, _) = provider.accept().await.unwrap();
        let (first_body, second_body) = tokio::join!(provider_request(&mut first), provider_request(&mut second));
        let (alpha, beta) = if first_body.contains("prompt-alpha") {
            (first_body, second_body)
        } else {
            (second_body, first_body)
        };
        assert!(alpha.contains("prompt-alpha") && alpha.contains("piped alpha") && alpha.contains("attached context"), "{alpha}");
        assert!(beta.contains("prompt-beta") && !beta.contains("prompt-alpha"), "{beta}");
        assert!(alpha.contains("workspace instructions"), "{alpha}");
        assert!(!beta.contains("workspace instructions"), "{beta}");
        assert!(alpha.contains("Mail marker"), "{alpha}");
        assert!(!beta.contains("Mail marker"), "{beta}");
        let alpha = serde_json::from_str::<Value>(&alpha).unwrap();
        let beta = serde_json::from_str::<Value>(&beta).unwrap();
        let default_tools = alpha["tools"].as_array().expect("default Mini tools");
        for name in ["read", "bash"] {
            assert!(default_tools.iter().any(|tool| tool["function"]["name"] == name), "{alpha}");
        }
        assert_eq!(beta["tools"].as_array().unwrap().len(), 1, "{beta}");
        assert_eq!(beta["tools"][0]["function"]["name"], "read", "{beta}");
        let (_, reply) = Client::handshake(&socket, &workspace).await;
        assert_eq!(reply["type"], "error", "{reply}");
        assert!(reply["message"].as_str().unwrap().contains("maxAgents: 2"), "{reply}");
        let ((), ()) = tokio::join!(complete(&mut first), complete(&mut second));
        let (a, b) = tokio::join!(a.wait_with_output(), b.wait_with_output());
        for finished in [a.unwrap(), b.unwrap()] {
            assert!(finished.status.success(), "{}", String::from_utf8_lossy(&finished.stderr));
            assert_eq!(finished.stdout, format!("{}\n", "area response ".repeat(8)).into_bytes());
        }
        let mut cancelled = spawn(&["--host", "work", "--mini", "prompt-cancel"]);
        drop(cancelled.stdin.take());
        let (mut request, _) = provider.accept().await.unwrap();
        assert!(provider_request(&mut request).await.contains("prompt-cancel"));
        request.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
        cancelled.kill().await.unwrap();
        match request.read(&mut [0]).await {
            Ok(0) => {},
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {},
            outcome => panic!("provider stream should close on cancellation: {outcome:?}"),
        }
        assert!(journals(&sessions).is_empty());
        assert!(!agent.join("local-host-v1/area-work/sessions").exists());
        let (session, opened) = Client::open(&socket, &workspace).await;
        assert_eq!(opened["host_pid"].as_u64(), daemon.id().map(u64::from));
        drop(session);
        daemon.kill().await.unwrap();
    }).await.expect("Host Mini probe timed out");
}

async fn area_probe() {
    let root = tempfile::Builder::new()
        .prefix("rh-areas-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    std::fs::create_dir(&agent).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = provider.local_addr().unwrap();
    write_fixture(&agent, address);
    std::fs::write(
        agent.join("host.json"),
        json!({"defaultArea":"alpha", "areas":{"alpha":{"tools":["read"]}}}).to_string(),
    )
    .unwrap();

    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let default_sessions = root.path().join("default-sessions");
    let mut alpha = spawn_daemon(root.path(), &agent, None, &default_sessions);
    let mut beta = spawn_daemon(root.path(), &agent, Some("beta"), &default_sessions);
    let mut default = spawn_daemon(root.path(), &agent, Some("default"), &default_sessions);

    let base = agent.join("local-host-v1");
    let alpha_socket = base.join("area-alpha/rpc.sock");
    let beta_socket = base.join("area-beta/rpc.sock");
    let default_socket = base.join("rpc.sock");
    let ((mut a, a_opened), (a2, a2_opened), (mut b, b_opened), (mut d, d_opened)) = tokio::join!(
        Client::open(&alpha_socket, &workspace),
        Client::open(&alpha_socket, &workspace),
        Client::open(&beta_socket, &workspace),
        Client::open(&default_socket, &workspace),
    );
    for (opened, daemon) in [
        (&a_opened, &alpha),
        (&a2_opened, &alpha),
        (&b_opened, &beta),
        (&d_opened, &default),
    ] {
        assert_eq!(opened["host_pid"].as_u64(), daemon.id().map(u64::from));
    }
    a.send(json!({"type":"get_state", "id":"area-tools"})).await;
    let state = a.until(|frame| frame["id"] == "area-tools").await;
    assert_eq!(state["result"]["activeTools"], json!(["read"]), "{state}");
    for key in ["session_id", "agent_id"] {
        let seen: std::collections::HashSet<_> = [&a_opened, &a2_opened, &b_opened, &d_opened]
            .into_iter()
            .map(|opened| opened[key].as_str().expect("session identity"))
            .collect();
        assert_eq!(seen.len(), 4, "{key} must be unique per session");
    }

    let prompts = ["prompt-alpha", "prompt-beta", "prompt-default"];
    let respond = tokio::spawn(async move {
        let mut bodies = Vec::new();
        for _ in 0..prompts.len() {
            let (mut socket, _) = provider.accept().await.unwrap();
            let body = provider_request(&mut socket).await;
            complete(&mut socket).await;
            bodies.push(body);
        }
        bodies
    });
    let prompt = |name: &str| json!({"type":"prompt", "id":name, "content":name});
    tokio::join!(
        a.send(prompt("prompt-alpha")),
        b.send(prompt("prompt-beta")),
        d.send(prompt("prompt-default")),
    );
    let settled = |frame: &Value| frame["type"] == "agent_settled";
    let (alpha_done, beta_done, default_done) =
        tokio::join!(a.until(settled), b.until(settled), d.until(settled));
    for frame in [&alpha_done, &beta_done, &default_done] {
        assert_eq!(frame["outcome"], "completed", "{frame}");
    }
    let bodies = respond.await.unwrap();
    let joined = bodies.join("\n");
    assert!(joined.contains("prompt-alpha"), "{joined}");
    assert!(joined.contains("prompt-beta"), "{joined}");
    assert!(joined.contains("prompt-default"), "{joined}");

    for (dir, opened, prompt) in [
        (base.join("area-alpha/sessions"), &a_opened, prompts[0]),
        (base.join("area-beta/sessions"), &b_opened, prompts[1]),
        (default_sessions, &d_opened, prompts[2]),
    ] {
        let id = opened["session_id"].as_str().unwrap();
        let logs = journals(&dir);
        let (_, journal) = logs
            .iter()
            .find(|(path, _)| path.file_stem().unwrap().to_string_lossy().ends_with(id))
            .unwrap_or_else(|| panic!("session {id} is missing from {}", dir.display()));
        for candidate in prompts {
            assert_eq!(journal.contains(candidate), candidate == prompt);
        }
    }
    assert!(!base.join("area-default").exists());

    drop((a, a2, b, d));
    for daemon in [&mut alpha, &mut beta, &mut default] {
        daemon.kill().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn named_areas_isolate_hosts_and_sessions() {
    timeout(Duration::from_secs(60), area_probe())
        .await
        .expect("area Host probe timed out");
}

#[test]
fn invalid_host_config_is_rejected_before_starting_daemon() {
    let root = tempfile::tempdir().unwrap();
    for config in [
        r#"{"defaultArea":"../other"}"#,
        r#"{"areas":{"Work":{}}}"#,
        r#"{"areas":{"work":{"tools":[""]}}}"#,
        r#"{"areas":{"work":{"unknown":true}}}"#,
        r#"{"areas":{"work":{"maxAgents":0}}}"#,
        r#"{"areas":{"work":{"maxAgents":257}}}"#,
        r#"{"areas":{"work":{"idleTimeoutSeconds":-1}}}"#,
    ] {
        std::fs::write(root.path().join("host.json"), config).unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rpi"))
            .args(["--host", "work"])
            .env("RPI_CODING_AGENT_DIR", root.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid Host configuration"), "{stderr}");
        assert!(!root.path().join("local-host-v1").exists());
    }
}

#[test]
fn package_runs_reject_host_before_starting_daemon() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("host.json"), "invalid Host configuration").unwrap();
    for host in ["--host", "--host=work"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rpi"))
            .args([
                "run",
                "package",
                "missing",
                host,
                "--mode",
                "rpc",
                "--offline",
            ])
            .current_dir(root.path())
            .env("RPI_CODING_AGENT_DIR", root.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("--host cannot be combined with `rpi run package`"),
            "{stderr}"
        );
        assert!(!root.path().join("local-host-v1").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cap_rejects_new_agents_and_idle_timeout_waits_for_settlement() {
    timeout(Duration::from_secs(25), capacity_probe())
        .await
        .expect("capacity and idle timeout probe timed out");
}

async fn capacity_probe() {
    let root = tempfile::Builder::new()
        .prefix("rh-cap-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    let workspace = root.path().join("project");
    let sessions = root.path().join("sessions");
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    write_fixture(&agent, provider.local_addr().unwrap());
    std::fs::write(
        agent.join("host.json"),
        r#"{"areas":{"default":{"maxAgents":1,"idleTimeoutSeconds":1}}}"#,
    )
    .unwrap();
    let mut daemon = spawn_daemon(root.path(), &agent, None, &sessions);
    let socket = agent.join("local-host-v1/rpc.sock");
    let (mut a, opened) = Client::open(&socket, &workspace).await;
    a.send(json!({"type":"prompt", "id":"slow", "content":"settle before expiration"}))
        .await;

    let mut model = {
        let (mut model, _) = provider.accept().await.unwrap();
        assert!(provider_request(&mut model)
            .await
            .contains("settle before expiration"));
        model
    };
    sleep(Duration::from_millis(1250)).await;
    let (_, rejected) = Client::handshake(&socket, &workspace).await;
    assert_eq!(rejected["type"], "error", "{rejected}");
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .contains("maxAgents: 1"),
        "{rejected}"
    );
    complete(&mut model).await;
    let settled = a.until(|frame| frame["type"] == "agent_settled").await;
    assert_eq!(settled["outcome"], "completed", "{settled}");

    let expired = a.until(|frame| frame["type"] == "host_idle_timeout").await;
    assert_eq!(expired["idleTimeoutSeconds"], 1, "{expired}");
    assert!(a.0.fill_buf().await.unwrap().is_empty());
    let (mut next, replacement) = loop {
        let (client, reply) = Client::handshake(&socket, &workspace).await;
        if reply["type"] == "opened" {
            break (client, reply);
        }
        assert!(
            reply["message"].as_str().unwrap().contains("maxAgents: 1"),
            "{reply}"
        );
        sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(replacement["host_pid"], opened["host_pid"]);
    assert_ne!(replacement["agent_id"], opened["agent_id"]);
    assert_ne!(replacement["session_id"], opened["session_id"]);
    assert!(journals(&sessions)
        .iter()
        .any(|(_, journal)| journal.contains("settle before expiration")));
    next.until(|frame| frame["type"] == "ready").await;
    next.send(json!({"type":"stop", "id":"stop"})).await;
    let stopped = next.until(|frame| frame["id"] == "stop").await;
    assert_eq!(stopped["success"], true, "{stopped}");
    next.0.read_to_end(&mut Vec::new()).await.unwrap();
    daemon.kill().await.unwrap();
}

async fn open_terminal(
    socket: &Path,
    workspace: &Path,
    regular: bool,
    osc52_limit: Option<usize>,
) -> Client {
    let mut geometry = json!({"columns": 100, "rows": 30, "width": 0, "height": 0});
    if let Some(limit) = osc52_limit {
        geometry["osc52_max_encoded_length"] = json!(limit);
    }
    let mut client = Client::connect(socket).await;
    client
        .send(json!({
            "version": 1,
            "workspace": workspace,
            "terminal": {
                "regular": regular, "theme": null, "no_themes": true, "images": "None",
                "geometry": geometry
            }
        }))
        .await;
    let opened = client.next().await;
    assert_eq!(opened["type"], "terminal_opened", "{opened}");
    client
}

async fn terminal_key(client: &mut Client, code: &str, modifiers: u8) {
    let code = match code {
        "Enter" | "Esc" => json!(code),
        _ => json!({"Char": code}),
    };
    client
        .send(json!({"Event":{"Key":{
            "code":code,"modifiers":modifiers,"kind":"Press","state":0
        }}}))
        .await;
}

async fn terminal_submit(client: &mut Client, text: &str) {
    client.send(json!({"Event":{"Paste":text}})).await;
    terminal_key(client, "Enter", 0).await;
}

async fn terminal_text(client: &mut Client, needle: &str) -> String {
    let mut output = String::new();
    timeout(Duration::from_secs(8), async {
        loop {
            let frame = client.next().await;
            assert!(
                frame.get("Finished").is_none(),
                "closed while waiting for {needle:?}: {output}"
            );
            if let Some(text) = frame["Write"].as_str() {
                output.push_str(text);
                if output.contains(needle) {
                    break;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}: {output:?}"));
    output
}

#[tokio::test]
async fn terminal_attachment_uses_client_osc52_limit_for_copy() {
    let root = tempfile::Builder::new()
        .prefix("rh-copy-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    let workspace = root.path().join("project");
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    write_fixture(&agent, provider.local_addr().unwrap());
    let mut daemon = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
    let socket = agent.join("local-host-v1/rpc.sock");

    for (regular, limit) in [(true, 256), (false, 4), (true, 0)] {
        let mut client = timeout(
            Duration::from_secs(8),
            open_terminal(&socket, &workspace, regular, Some(limit)),
        )
        .await
        .expect("timed out opening a clipboard test attachment");
        terminal_submit(&mut client, "reply for clipboard").await;
        let (mut upstream, _) = timeout(Duration::from_secs(8), provider.accept())
            .await
            .expect("timed out waiting for the clipboard test provider request")
            .unwrap();
        assert!(provider_request(&mut upstream)
            .await
            .contains("reply for clipboard"));
        complete(&mut upstream).await;
        terminal_text(&mut client, "area response").await;
        terminal_submit(&mut client, "/copy").await;

        terminal_submit(&mut client, "/exit").await;
        let output = timeout(Duration::from_secs(8), async {
            let mut output = String::new();
            loop {
                let frame = client.next().await;
                if let Some(code) = frame.get("Finished") {
                    assert_eq!(code, 0);
                    break output;
                }
                if let Some(text) = frame["Write"].as_str() {
                    output.push_str(text);
                }
            }
        })
        .await
        .expect("clipboard test attachment did not finish");
        if limit == 256 {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode("area response ".repeat(8));
            assert!(
                output.contains(&format!("\x1b]52;c;{encoded}\x07")),
                "{output:?}"
            );
        } else {
            assert!(!output.contains("\x1b]52;"), "{output:?}");
        }
    }
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn terminal_attachment_releases_session_writer_on_exit_and_disconnect() {
    timeout(Duration::from_secs(30), async {
        let root = tempfile::Builder::new()
            .prefix("rh-")
            .tempdir_in("/tmp")
            .unwrap();
        let agent = root.path().join("agent");
        let workspace = root.path().join("project");
        let sessions = root.path().join("sessions");
        std::fs::create_dir(&agent).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_fixture(&agent, provider.local_addr().unwrap());
        let mut daemon = spawn_daemon(root.path(), &agent, None, &sessions);
        let socket = agent.join("local-host-v1/rpc.sock");

        for (regular, prompt, selector_open, streaming) in [
            (true, "before idle exit", false, false),
            (false, "before disconnect with model selector", true, false),
            (false, "before disconnect while streaming", false, true),
            (true, "before exit while streaming", false, true),
        ] {
            let mut terminal = open_terminal(&socket, &workspace, regular, None).await;
            terminal_submit(&mut terminal, prompt).await;
            let (mut upstream, _) = provider.accept().await.unwrap();
            assert!(provider_request(&mut upstream).await.contains(prompt));
            if streaming {
                upstream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await
                    .unwrap();
                let text = "partial response ".repeat(8);
                let delta = json!({"choices":[{"index":0,"delta":{"content":text}}]});
                chunk(&mut upstream, &format!("data: {delta}\n\n")).await;
                terminal_text(&mut terminal, "partial response").await;
            } else {
                complete(&mut upstream).await;
                terminal_text(&mut terminal, "area response").await;
            }
            if selector_open {
                terminal_submit(&mut terminal, "/model").await;
                terminal_text(&mut terminal, "Select model").await;
            }

            if regular {
                terminal_submit(&mut terminal, "/exit").await;
                let finished = terminal
                    .until(|frame| frame.get("Finished").is_some())
                    .await;
                assert_eq!(finished["Finished"], 0);
            } else {
                terminal.0.get_mut().shutdown().await.unwrap();
            }
            terminal.0.read_to_end(&mut Vec::new()).await.unwrap();
            drop(terminal);
            if streaming {
                assert_eq!(upstream.read(&mut [0]).await.unwrap(), 0);
            }

            let (journal, _) = journals(&sessions)
                .into_iter()
                .find(|(_, text)| text.contains(prompt))
                .expect("terminal session journal must contain the prompt");
            let mut reopened = Client::connect(&socket).await;
            reopened
                .send(json!({"version": 1, "workspace": workspace, "rpc": {
                    "session": journal, "no_session": false, "native_durable": false,
                    "snapshots": true, "permission_gate": false, "bypass": false
                }}))
                .await;
            let reply = reopened.next().await;
            assert_eq!(reply["type"], "opened", "{reply}");
            assert_eq!(reply["host_pid"].as_u64(), daemon.id().map(u64::from));
            reopened.until(|frame| frame["type"] == "ready").await;
            assert!(reopened.history().await.contains(prompt));
            reopened.0.get_mut().shutdown().await.unwrap();
            reopened.0.read_to_end(&mut Vec::new()).await.unwrap();
        }
        daemon.kill().await.unwrap();
    })
    .await
    .expect("terminal session did not retire and reopen");
}

#[tokio::test]
async fn terminal_attachment_runs_native_session_commands_in_the_host() {
    let extension = resource_fixture::Fixture::build().await;
    timeout(Duration::from_secs(30), async {
        let root = tempfile::Builder::new()
            .prefix("rh-tui-")
            .tempdir_in("/tmp")
            .unwrap();
        let agent = root.path().join("agent");
        let workspace = root.path().join("project");
        let sessions = root.path().join("sessions");
        let extensions = agent.join("extensions");
        std::fs::create_dir_all(&extensions).unwrap();
        std::fs::copy(
            &extension.library,
            extensions.join(extension.library.file_name().unwrap()),
        )
        .unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_fixture(&agent, provider.local_addr().unwrap());
        std::fs::write(
            agent.join("host.json"),
            r#"{"areas":{"default":{"maxAgents":2}}}"#,
        )
        .unwrap();
        let mut daemon = spawn_daemon(root.path(), &agent, None, &sessions);
        let socket = agent.join("local-host-v1/rpc.sock");
        let (mut regular, mut fullscreen) = tokio::join!(
            open_terminal(&socket, &workspace, true, None),
            open_terminal(&socket, &workspace, false, None)
        );
        assert!(!terminal_text(&mut regular, "echo")
            .await
            .contains("\x1b[?1049h"));
        assert!(terminal_text(&mut fullscreen, "echo")
            .await
            .contains("\x1b[?1049h"));
        assert_eq!(
            extension
                .assert_registrations(&root.path().join("registrations.log"))
                .lines()
                .count(),
            2
        );
        let (_, rejected) = Client::handshake(&socket, &workspace).await;
        assert!(rejected["message"]
            .as_str()
            .unwrap()
            .contains("maxAgents: 2"));

        terminal_submit(&mut regular, "/name terminal-one").await;
        terminal_text(&mut regular, "Session renamed to").await;
        terminal_submit(&mut regular, "/reload").await;
        terminal_text(&mut regular, "Reloaded 1 plugin(s)").await;
        assert_eq!(
            extension
                .assert_registrations(&root.path().join("registrations.log"))
                .lines()
                .count(),
            3
        );
        terminal_submit(&mut regular, "run from the native TUI").await;
        let (mut upstream, _) = timeout(Duration::from_secs(8), provider.accept())
            .await
            .expect("timed out waiting for the first provider request")
            .unwrap();
        let request: Value = serde_json::from_str(&provider_request(&mut upstream).await).unwrap();
        assert!(request["messages"]
            .to_string()
            .contains("run from the native TUI"));
        let mut tools: Vec<_> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        tools.sort_unstable();
        assert_eq!(
            tools,
            ["bash", "docs", "durable", "echo", "edit", "read", "write"]
        );
        sse_reply(
            &mut upstream,
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"host-echo","type":"function",
            "function":{"name":"echo","arguments":json!({"text":"TOOL_FROM_HOST"}).to_string()}
        }]},"finish_reason":"tool_calls"}]}),
        )
        .await;
        drop(upstream);
        let (mut upstream, _) = timeout(Duration::from_secs(8), provider.accept())
            .await
            .expect("timed out waiting for the tool result provider request")
            .unwrap();
        assert!(provider_request(&mut upstream)
            .await
            .contains("echo: TOOL_FROM_HOST"));
        complete(&mut upstream).await;
        // The fixture also transforms model text after a tool result.
        terminal_text(&mut regular, "AREA RESPONSE").await;
        terminal_submit(&mut regular, "/tree").await;
        terminal_text(&mut regular, "Session tree").await;
        terminal_key(&mut regular, "Esc", 0).await;
        terminal_submit(&mut regular, "/session").await;
        terminal_text(&mut regular, "Tab: all projects").await;
        terminal_key(&mut regular, "Esc", 0).await;
        terminal_submit(&mut regular, "/new").await;
        terminal_text(&mut regular, "Started new session").await;
        terminal_key(&mut regular, "d", 2).await;
        assert_eq!(
            regular.until(|frame| frame.get("Finished").is_some()).await["Finished"],
            0
        );

        terminal_submit(&mut fullscreen, "/name terminal-two").await;
        terminal_text(&mut fullscreen, "terminal-two").await;
        terminal_key(&mut fullscreen, "d", 2).await;
        assert_eq!(
            fullscreen
                .until(|frame| frame.get("Finished").is_some())
                .await["Finished"],
            0
        );
        let journals = journals(&sessions);
        let first = journals
            .iter()
            .find(|(_, text)| text.contains("run from the native TUI"))
            .unwrap();
        assert!(first.1.contains("terminal-one") && first.1.contains("operation_finished"));
        let second = journals
            .iter()
            .find(|(_, text)| text.contains("terminal-two"))
            .unwrap();
        assert_ne!(first.0, second.0);
        assert!(daemon.try_wait().unwrap().is_none());
        daemon.kill().await.unwrap();
    })
    .await
    .expect("native Host TUI probe timed out");
}

// A spawner with a real child (not an exec), so killing it leaves the child
// reparented. The process-group guard also cleans up on timeout or panic.
struct SpawnerGroup(nix::unistd::Pid);

impl Drop for SpawnerGroup {
    fn drop(&mut self) {
        use nix::sys::signal::{killpg, Signal};
        let _ = killpg(self.0, Signal::SIGKILL);
    }
}

fn spawn_with_controller_env(
    root: &Path,
    agent: &Path,
    args: &[&str],
) -> (tokio::process::Child, SpawnerGroup) {
    spawn_with_rpc_parent(root, agent, args, "1")
}

fn spawn_with_rpc_parent(
    root: &Path,
    agent: &Path,
    args: &[&str],
    cancel_on_eof: &str,
) -> (tokio::process::Child, SpawnerGroup) {
    let child = Command::new("/bin/sh")
        .process_group(0)
        // Non-interactive shells redirect an asynchronous command's stdin
        // to /dev/null unless explicitly redirected.
        .args([
            "-c",
            "exec 3<&0; \"$@\" <&3 3<&- & wait",
            "sh",
            env!("CARGO_BIN_EXE_rpi"),
        ])
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("RPI_CODING_AGENT_DIR", agent)
        .env("RPI_EXTENSIONS_DIR", agent.join("extensions"))
        .env("RPI_OFFLINE", "1")
        .env("RPI_CODING_AGENT_SESSION_DIR", root.join("sessions"))
        .env("RPI_RPC_CANCEL_ON_EOF", cancel_on_eof)
        .env("RPI_RPC_LOCAL_USER_SHELL", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let group = SpawnerGroup(nix::unistd::Pid::from_raw(child.id().unwrap() as i32));
    (child, group)
}

#[tokio::test]
async fn controller_owned_stdio_exits_when_its_parent_dies_with_stdin_open() {
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    std::fs::create_dir(&agent).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());
    let (mut spawner, _group) = spawn_with_controller_env(
        root.path(),
        &agent,
        &["--mode", "rpc", "--no-native-durable", "--no-session"],
    );
    let mut stdin = spawner.stdin.take().unwrap();
    let mut frames = BufReader::new(spawner.stdout.take().unwrap()).lines();
    timeout(Duration::from_secs(20), async {
        loop {
            let line = frames.next_line().await.unwrap().expect("RPC must become ready");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["type"] == "ready" {
                break;
            }
        }
        // Verify the environment in a real tool subprocess without mutating
        // the test runner's process-wide environment.
        let command = json!({"type":"run_user_shell", "id":"env", "command":"printf '%s' \"${RPI_RPC_CANCEL_ON_EOF-unset}\"", "excludeFromContext":true});
        stdin.write_all(format!("{command}\n").as_bytes()).await.unwrap();
        loop {
            let line = frames.next_line().await.unwrap().expect("shell must finish");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "env" {
                assert_eq!(frame["success"], true, "{frame}");
            }
            if frame["type"] == "user_shell_finished" {
                assert_eq!(frame["message"]["data"]["output"], "unset", "{frame}");
                break;
            }
        }
    })
    .await
    .expect("stdio child did not start and run a shell command");

    spawner.kill().await.unwrap();
    timeout(Duration::from_secs(5), async {
        while frames.next_line().await.unwrap().is_some() {}
    })
    .await
    .expect("stdio child must exit without waiting for stdin EOF");
    drop(stdin);
}

#[tokio::test]
async fn shared_host_survives_spawner_exit() {
    let root = tempfile::Builder::new()
        .prefix("rh-parent-")
        .tempdir_in("/tmp")
        .unwrap();
    let agent = root.path().join("agent");
    let workspace = root.path().join("project");
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());
    let (mut spawner, _group) =
        spawn_with_controller_env(root.path(), &agent, &["__rpi_local_host"]);
    let socket = agent.join("local-host-v1/rpc.sock");
    timeout(Duration::from_secs(20), async {
        let (mut session, opened) = Client::open(&socket, &workspace).await;
        spawner.kill().await.unwrap();
        let pid = nix::unistd::Pid::from_raw(opened["host_pid"].as_i64().unwrap() as i32);
        // Wait longer than the stdio watchdog's poll and hard-exit grace.
        sleep(Duration::from_secs(11)).await;
        session.send(json!({"type":"ping", "id":"existing"})).await;
        let pong = session.until(|frame| frame["id"] == "existing").await;
        assert_eq!(pong["success"], true, "{pong}");
        let (_, fresh) = Client::open(&socket, &workspace).await;
        assert_eq!(fresh["host_pid"], opened["host_pid"]);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    })
    .await
    .expect("Host daemon did not serve requests after its spawner exited");
}

async fn start_shell_fixture(provider: &TcpListener, workspace: &Path) -> nix::unistd::Pid {
    let (mut upstream, _) = provider.accept().await.unwrap();
    let request = provider_request(&mut upstream).await;
    assert!(request.contains("run the shell fixture"));
    sse_reply(&mut upstream, json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"host-bash","type":"function",
            "function":{"name":"bash","arguments":json!({"command":"echo $$ > shell.pid; exec sleep 60"}).to_string()}
        }]},"finish_reason":"tool_calls"}]})).await;
    drop(upstream);
    loop {
        if let Some(pid) = std::fs::read_to_string(workspace.join("shell.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        {
            return nix::unistd::Pid::from_raw(pid);
        }
        sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn host_reaps_disconnected_shell_and_reopens_with_inherited_signal_mask() {
    use nix::sys::signal::{kill, SigSet, SigmaskHow, Signal};
    use nix::unistd::Pid;

    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    write_fixture(&agent, provider.local_addr().unwrap());
    // Simulate a GUI launcher that blocks these signals. Restore the current
    // test thread's mask immediately after spawn, before yielding to Tokio.
    let mut blocked = SigSet::empty();
    blocked.add(Signal::SIGCHLD);
    blocked.add(Signal::SIGTERM);
    let prior = blocked.thread_swap_mask(SigmaskHow::SIG_BLOCK).unwrap();
    let mut daemon = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
    prior.thread_set_mask().unwrap();
    let socket = default_host_socket(&agent);
    let pid = Pid::from_raw(daemon.id().unwrap() as i32);
    timeout(Duration::from_secs(20), async {
        let (mut client, opened) = Client::open(&socket, &workspace).await;
        client
            .send(json!({"type":"prompt", "id":"shell", "content":"run the shell fixture"}))
            .await;
        let shell = start_shell_fixture(&provider, &workspace).await;
        client.0.get_mut().shutdown().await.unwrap();
        client.0.read_to_end(&mut Vec::new()).await.unwrap();
        assert_eq!(
            kill(shell, None),
            Err(nix::errno::Errno::ESRCH),
            "shell still alive or unreaped"
        );
        let mut reopened = Client::connect(&socket).await;
        reopened
            .send(json!({"version":1,"workspace":workspace,"rpc":{
                "session_id":opened["session_id"],"no_session":false,"native_durable":false,
                "snapshots":true,"permission_gate":false,"bypass":false
            }}))
            .await;
        let reply = reopened.next().await;
        assert_eq!(reply["type"], "opened", "{reply}");
        assert_eq!(reply["host_pid"], opened["host_pid"]);
        assert_eq!(reply["session_id"], opened["session_id"]);
        reopened.until(|frame| frame["type"] == "ready").await;
        assert!(reopened.history().await.contains("run the shell fixture"));
        drop(reopened);
    })
    .await
    .expect("Host did not settle the shell and release its writer");
    kill(pid, Signal::SIGTERM).unwrap();
    let status = timeout(Duration::from_secs(8), daemon.wait())
        .await
        .expect("Host ignored SIGTERM")
        .unwrap();
    assert!(status.success());
    assert!(!socket.exists());
}

#[tokio::test]
async fn host_rpc_bridge_disconnects_if_controller_dies_during_handshake() {
    use std::os::unix::fs::DirBuilderExt;
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("a");
    let directory = agent.join("local-host-v1");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let socket = default_host_socket(&agent);
    if let Some(parent) = socket.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .unwrap();
    }
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (mut spawner, _group) = spawn_with_controller_env(
        root.path(),
        &agent,
        &["--host", "--mode", "rpc", "--no-native-durable"],
    );
    timeout(Duration::from_secs(10), async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut bridge = BufReader::new(stream);
        let mut line = String::new();
        bridge.read_line(&mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert!(request["rpc"].is_object());
        // Never acknowledge OpenSession. EOF should beat the startup timeout
        // and the parent's ten-second hard-exit guard.
        let stdin = spawner.stdin.take().unwrap();
        spawner.kill().await.unwrap();
        timeout(Duration::from_secs(4), bridge.read_to_end(&mut Vec::new()))
            .await
            .expect("bridge waited for Host startup after controller exit")
            .unwrap();
        drop(stdin);
    })
    .await
    .expect("bridge did not open the fixture socket");
    std::fs::remove_file(socket).unwrap();
}

#[tokio::test]
async fn host_rpc_bridge_without_opt_in_forwards_final_replies_after_parent_exit() {
    timeout(Duration::from_secs(15), async {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join("agent");
        std::fs::create_dir(&agent).unwrap();
        write_fixture(&agent, "127.0.0.1:1".parse().unwrap());
        let mut daemon = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
        drop(Client::connect(&default_host_socket(&agent)).await);
        let (mut spawner, _group) = spawn_with_rpc_parent(
            root.path(),
            &agent,
            &["--host", "--mode", "rpc", "--no-native-durable"],
            "0",
        );
        let mut stdin = spawner.stdin.take().unwrap();
        let mut frames = BufReader::new(spawner.stdout.take().unwrap()).lines();
        loop {
            let line = frames.next_line().await.unwrap().unwrap();
            if serde_json::from_str::<Value>(&line).unwrap()["type"] == "ready" {
                break;
            }
        }
        spawner.kill().await.unwrap();
        // Allow two watchdog intervals, then send a frame spanning several
        // input chunks. The final response must survive ordinary stdin EOF.
        sleep(Duration::from_millis(1100)).await;
        let ping = json!({"id":"last", "type":"ping", "padding":"x".repeat(32768)});
        stdin
            .write_all(format!("{ping}\n").as_bytes())
            .await
            .unwrap();
        drop(stdin);
        let mut replies = 0;
        while let Some(line) = frames.next_line().await.unwrap() {
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "last" {
                assert_eq!(frame["success"], true, "{frame}");
                replies += 1;
            }
        }
        assert_eq!(replies, 1);
        daemon.kill().await.unwrap();
    })
    .await
    .expect("unowned Host bridge did not forward the final reply");
}

#[tokio::test]
async fn host_rpc_bridge_releases_writer_when_controller_dies_with_stdin_open() {
    bridge_parent_exit(false).await;
}

#[tokio::test]
async fn host_rpc_bridge_reaps_active_shell_before_reopening() {
    bridge_parent_exit(true).await;
}

async fn bridge_parent_exit(with_shell: bool) {
    timeout(Duration::from_secs(18), async {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join("agent");
        std::fs::create_dir(&agent).unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        write_fixture(&agent, provider.local_addr().unwrap());
        let mut daemon = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
        let socket = default_host_socket(&agent);
        let (mut peer, opened) = Client::open(&socket, root.path()).await;
        let (mut spawner, _group) = spawn_with_controller_env(
            root.path(),
            &agent,
            &["--host", "--mode", "rpc", "--no-native-durable"],
        );
        let mut stdin = spawner.stdin.take().unwrap();
        let mut frames = BufReader::new(spawner.stdout.take().unwrap()).lines();
        stdin
            .write_all(b"{\"id\":1,\"type\":\"get_state\"}\n")
            .await
            .unwrap();
        let id = loop {
            let line = frames.next_line().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == 1 {
                break frame["data"]["sessionId"].as_str().unwrap().to_owned();
            }
        };
        let shell = if with_shell {
            stdin
                .write_all(
                    b"{\"id\":2,\"type\":\"prompt\",\"content\":\"run the shell fixture\"}\n",
                )
                .await
                .unwrap();
            Some(start_shell_fixture(&provider, root.path()).await)
        } else {
            None
        };
        spawner.kill().await.unwrap();
        timeout(Duration::from_secs(5), async {
            while frames.next_line().await.unwrap().is_some() {}
        })
        .await
        .expect("Host RPC bridge retained the session after controller exit");
        if let Some(shell) = shell {
            assert_eq!(
                nix::sys::signal::kill(shell, None),
                Err(nix::errno::Errno::ESRCH)
            );
        }
        let mut reopened = Client::connect(&socket).await;
        reopened
            .send(json!({"version":1,"workspace":root.path(),"rpc":{
                "session_id":id,"no_session":false,"native_durable":false,
                "snapshots":true,"permission_gate":false,"bypass":false
            }}))
            .await;
        let reply = reopened.next().await;
        assert_eq!(reply["type"], "opened", "{reply}");
        assert_eq!(reply["session_id"], id);
        assert_eq!(reply["host_pid"], opened["host_pid"]);
        peer.send(json!({"id":"still-open", "type":"ping"})).await;
        assert_eq!(
            peer.until(|frame| frame["id"] == "still-open").await["success"],
            true
        );
        drop(stdin);
        daemon.kill().await.unwrap();
    })
    .await
    .expect("Host RPC bridge lifecycle timed out");
}

#[tokio::test]
async fn full_host_shutdown_skips_partial_rejected_handshakes() {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().join("agent");
    std::fs::create_dir(&agent).unwrap();
    write_fixture(&agent, "127.0.0.1:1".parse().unwrap());
    std::fs::write(
        agent.join("host.json"),
        r#"{"areas":{"default":{"maxAgents":1}}}"#,
    )
    .unwrap();
    let mut daemon = spawn_daemon(root.path(), &agent, None, &root.path().join("sessions"));
    let socket = default_host_socket(&agent);
    let (session, pending) = timeout(Duration::from_secs(15), async {
        let (session, _) = Client::open(&socket, root.path()).await;
        let mut pending = Client::connect(&socket).await;
        pending.0.get_mut().write_all(b"{").await.unwrap();
        // A later connection being rejected proves the pending one was accepted.
        let (_, reply) = Client::handshake(&socket, root.path()).await;
        assert!(reply["message"].as_str().unwrap().contains("maxAgents: 1"));
        (session, pending)
    })
    .await
    .unwrap();
    kill(Pid::from_raw(daemon.id().unwrap() as i32), Signal::SIGTERM).unwrap();
    let status = timeout(Duration::from_secs(3), daemon.wait())
        .await
        .expect("shutdown waited for a rejected handshake")
        .unwrap();
    assert!(status.success());
    drop((session, pending));
}
