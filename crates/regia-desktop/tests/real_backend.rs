//! Process-level coverage against the actual daemon and CLI binaries.
#![cfg(unix)]

use regia_client::Transport;
use regia_desktop::{
    backend::{Backend, ConnectionState, RealBackend},
    model::RowKind,
    state::{AppState, UiCommand, UiEvent, run_driver},
};
use regia_protocol::{
    CommandId, EventEnvelope,
    event::{EventPayload, PermissionDecision, TurnOutcome},
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::mpsc,
};

struct Fixture {
    root: PathBuf,
    daemon: Child,
    binary_dir: PathBuf,
}
impl Fixture {
    async fn new(plan: &str) -> Self {
        static BINARY_DIR: OnceLock<PathBuf> = OnceLock::new();
        let binary_dir = BINARY_DIR
            .get_or_init(|| {
                let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                let output = std::process::Command::new(env!("CARGO"))
                    .current_dir(workspace)
                    .args([
                        "build",
                        "-p",
                        "regia-daemon",
                        "-p",
                        "regia-cli",
                        "--message-format=json",
                    ])
                    .output()
                    .expect("build daemon and CLI for integration tests");
                assert!(
                    output.status.success(),
                    "integration binary build failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let mut daemon = None;
                let mut cli = None;
                for line in output.stdout.split(|byte| *byte == b'\n') {
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                        continue;
                    };
                    if value["reason"] != "compiler-artifact" {
                        continue;
                    }
                    let Some(path) = value["executable"].as_str() else {
                        continue;
                    };
                    match value["target"]["name"].as_str() {
                        Some("regiad") => daemon = Some(PathBuf::from(path)),
                        Some("regia") => cli = Some(PathBuf::from(path)),
                        _ => {}
                    }
                }
                let daemon = daemon.expect("cargo did not report regiad executable");
                let cli = cli.expect("cargo did not report regia executable");
                let directory = daemon.parent().unwrap();
                assert_eq!(cli.parent(), Some(directory));
                directory.to_owned()
            })
            .clone();
        let root = Path::new("/tmp").join(format!("rgd-{}-{}", std::process::id(), CommandId::new()));
        std::fs::create_dir(&root).unwrap();
        let daemon = Self::spawn(&binary_dir, &root, plan);
        let mut fixture = Self {
            root,
            daemon,
            binary_dir,
        };
        fixture.ready().await;
        fixture
    }
    fn spawn(bin: &Path, root: &Path, plan: &str) -> Child {
        Command::new(bin.join("regiad"))
            .arg("serve")
            .env("XDG_RUNTIME_DIR", root)
            .env("XDG_STATE_HOME", root)
            .env("REGIA_FAKE_PROVIDER", plan)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }
    fn socket(&self) -> PathBuf {
        self.root.join("regia/regiad.sock")
    }
    async fn ready(&mut self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if tokio::net::UnixStream::connect(self.socket()).await.is_ok() {
                    break;
                }
                assert!(self.daemon.try_wait().unwrap().is_none(), "daemon exited before ready");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("daemon readiness timed out");
    }
    async fn cli(&self, args: &[&str]) -> serde_json::Value {
        let output = Command::new(self.binary_dir.join("regia"))
            .arg("--json")
            .arg("--socket")
            .arg(self.socket())
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "CLI failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.start_kill();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn until(
    state: &mut AppState,
    events: &mut mpsc::UnboundedReceiver<UiEvent>,
    condition: impl Fn(&AppState) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition(state) {
            let event = events.recv().await.expect("driver stopped");
            if let UiEvent::ActionFailed { hint, error } = &event {
                panic!("{hint}: {error:?}");
            }
            if let UiEvent::CommandFailed { command, error } = &event {
                panic!("{command:?}: {error:?}");
            }
            state.apply_ui_event(event);
        }
    })
    .await
    .expect("timed out waiting for desktop state");
}

async fn until_allow_failures(
    state: &mut AppState,
    events: &mut mpsc::UnboundedReceiver<UiEvent>,
    condition: impl Fn(&AppState) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition(state) {
            state.apply_ui_event(events.recv().await.expect("driver stopped"));
        }
    })
    .await
    .expect("timed out waiting for desktop state");
}

#[tokio::test]
#[ignore]
async fn daemon_autostart_child() {
    if std::env::var_os("REGIA_AUTOSTART_CHILD").is_none() {
        return;
    }
    let backend = RealBackend::new();
    let _events = backend.ordered_notifications();
    backend
        .hello(regia_desktop::backend::default_hello_params())
        .await
        .unwrap();
}

#[tokio::test]
async fn autostarted_daemon_survives_desktop_process_exit() {
    struct ShutdownOnDrop {
        binary: PathBuf,
        socket: PathBuf,
    }
    impl Drop for ShutdownOnDrop {
        fn drop(&mut self) {
            let _ = std::process::Command::new(&self.binary)
                .arg("--socket")
                .arg(&self.socket)
                .args(["daemon", "stop"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let mut fixture = Fixture::new("1").await;
    fixture.daemon.kill().await.unwrap();
    fixture.daemon.wait().await.unwrap();
    let _cleanup = ShutdownOnDrop {
        binary: fixture.binary_dir.join("regia"),
        socket: fixture.socket(),
    };
    let mut paths = vec![fixture.binary_dir.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    let output = Command::new("/proc/self/exe")
        .args(["--exact", "daemon_autostart_child", "--ignored", "--nocapture"])
        .env("REGIA_AUTOSTART_CHILD", "1")
        .env("XDG_RUNTIME_DIR", &fixture.root)
        .env("XDG_STATE_HOME", &fixture.root)
        .env("REGIA_FAKE_PROVIDER", "1")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "desktop helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let client = regia_client::Client::new(Transport::Unix(fixture.socket()));
    let status: regia_protocol::methods::DaemonStatus =
        client.request("daemon.status", &serde_json::json!({})).await.unwrap();
    let pgid = Command::new("ps")
        .args(["-o", "pgid=", "-p", &status.pid.to_string()])
        .output()
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&pgid.stdout).trim(), status.pid.to_string());
    let _: serde_json::Value = client.request("daemon.shutdown", &serde_json::json!({})).await.unwrap();
}

#[tokio::test]
#[ignore]
async fn missing_runtime_child() {
    if std::env::var_os("REGIA_MISSING_RUNTIME_CHILD").is_none() {
        return;
    }
    let backend = RealBackend::new();
    let mut connection = backend.connection();
    assert_eq!(*connection.borrow_and_update(), ConnectionState::DaemonUnavailable);
    let error = backend
        .hello(regia_desktop::backend::default_hello_params())
        .await
        .unwrap_err();
    assert!(error.detail.unwrap().contains("XDG_RUNTIME_DIR"));
}

#[tokio::test]
async fn missing_runtime_configuration_fails_immediately() {
    let output = Command::new("/proc/self/exe")
        .args(["--exact", "missing_runtime_child", "--ignored", "--nocapture"])
        .env("REGIA_MISSING_RUNTIME_CHILD", "1")
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore]
async fn failing_daemon_child() {
    if std::env::var_os("REGIA_FAILING_DAEMON_CHILD").is_none() {
        return;
    }
    let backend = RealBackend::new();
    let _events = backend.ordered_notifications();
    let error = backend
        .hello(regia_desktop::backend::default_hello_params())
        .await
        .unwrap_err();
    assert_eq!(error.kind, regia_protocol::ErrorKind::Internal);
    let pid_path = PathBuf::from(std::env::var_os("REGIA_TEST_PID_FILE").unwrap());
    let pid = std::fs::read_to_string(pid_path).unwrap();
    assert!(
        !Path::new("/proc").join(pid.trim()).exists(),
        "exited daemon must be reaped"
    );
}

#[tokio::test]
async fn immediately_exiting_daemon_is_reported_logged_and_reaped() {
    use std::os::unix::fs::PermissionsExt;
    let mut fixture = Fixture::new("1").await;
    fixture.daemon.kill().await.unwrap();
    fixture.daemon.wait().await.unwrap();
    let bin = fixture.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let program = bin.join("regiad");
    std::fs::write(
        &program,
        "#!/bin/sh\necho $$ > \"$REGIA_TEST_PID_FILE\"\necho startup-diagnostic >&2\nexit 7\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let executable = std::fs::read_link("/proc/self/exe").expect("this Linux test requires readable /proc/self/exe");
    let executable_dir = executable.parent().expect("test executable has a parent directory");
    let helper_dir = executable_dir.join(format!("regia-helper-{}", CommandId::new()));
    std::fs::create_dir(&helper_dir).expect("test executable directory must be writable and executable");
    let helper = helper_dir.join("helper");
    std::fs::copy("/proc/self/exe", &helper).expect("copy test executable from procfs");
    let sibling = helper_dir.join("regiad");
    std::fs::write(&sibling, "not executable").unwrap();
    std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o644)).unwrap();
    let output = Command::new(&helper)
        .args(["--exact", "failing_daemon_child", "--ignored", "--nocapture"])
        .env("REGIA_FAILING_DAEMON_CHILD", "1")
        .env("REGIA_TEST_PID_FILE", fixture.root.join("pid"))
        .env("XDG_RUNTIME_DIR", &fixture.root)
        .env("XDG_STATE_HOME", &fixture.root)
        .env("PATH", &bin)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        std::fs::read_to_string(fixture.root.join("regia/regiad.log"))
            .unwrap()
            .contains("startup-diagnostic")
    );
    std::fs::remove_dir_all(helper_dir).expect("remove test helper directory");
}

#[tokio::test]
async fn incompatible_daemon_is_reported_without_waiting_for_timeout() {
    use tokio::io::AsyncWriteExt;
    let fixture = Fixture::new("1").await;
    let path = fixture.root.join("incompatible.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let request: serde_json::Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let response = serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "error":{"code":-32000,"message":"protocol_incompatible","data":{"kind":"protocol_incompatible"}}});
        writer.write_all(format!("{response}\n").as_bytes()).await.unwrap();
    });
    let backend = RealBackend::with_transport(Transport::Unix(path), true);
    let _events = backend.ordered_notifications();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        backend.hello(regia_desktop::backend::default_hello_params()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.kind, regia_protocol::ErrorKind::ProtocolIncompatible);
    server.await.unwrap();
}

#[tokio::test]
async fn stopped_daemon_becomes_reconnecting_and_recovers() {
    let fixture = Fixture::new("text").await;
    let backend = RealBackend::with_transport(Transport::Unix(fixture.socket()), false);
    let _events = backend.ordered_notifications();
    let mut connection = backend.connection();
    backend
        .hello(regia_desktop::backend::default_hello_params())
        .await
        .unwrap();
    let pid = fixture.daemon.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-STOP", &pid])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(
        Duration::from_secs(20),
        connection.wait_for(|state| *state != ConnectionState::Connected),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        std::process::Command::new("kill")
            .args(["-CONT", &pid])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(
        Duration::from_secs(20),
        connection.wait_for(|state| *state == ConnectionState::Connected),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn real_daemon_permission_cross_client_and_restart() {
    let mut fixture = Fixture::new("permission").await;
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(fixture.socket()), false));
    let mut source = backend.ordered_notifications();
    let (forward_tx, notifications) = mpsc::unbounded_channel();
    let delivered = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = delivered.clone();
    let forwarder = tokio::spawn(async move {
        while let Some(notification) = source.recv().await {
            if let regia_desktop::backend::Notification::Event(event) = &notification.notification {
                recorded.lock().unwrap().push(event.host_seq);
            }
            if forward_tx.send(notification).is_err() {
                break;
            }
        }
    });
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, event_tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some()
            && s.connection() == ConnectionState::Connected
            && !s.providers.is_empty()
            && s.view.cursor().is_some()
    })
    .await;
    let baseline = state.view.cursor().unwrap();
    assert!(state.providers.iter().any(|p| p.id == "fake" && p.available));
    state
        .commands
        .send(UiCommand::CreateThread {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: regia_protocol::ids::CommandId::new(),
            provider: "fake".into(),
            cwd: fixture.root.display().to_string(),
            title: Some("desktop integration".into()),
        })
        .unwrap();
    until(&mut state, &mut events, |s| s.view.selected().is_some()).await;
    let thread = state.view.selected().unwrap();
    let listing = fixture.cli(&["thread", "list"]).await;
    assert!(
        listing["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["thread_id"] == thread.to_string())
    );
    assert!(state.dispatch_command(UiCommand::SendMessage {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread,
        text: "hello".into()
    }));
    until(&mut state, &mut events, |s| {
        s.view.thread(thread).is_some_and(|t| !t.pending_permissions.is_empty())
    })
    .await;
    let request = *state
        .view
        .thread(thread)
        .unwrap()
        .pending_permissions
        .iter()
        .next()
        .unwrap();
    fixture
        .cli(&[
            "permission",
            "respond",
            &thread.to_string(),
            &request.to_string(),
            "allow",
        ])
        .await;
    until(&mut state, &mut events, |s| {
        s.view.thread(thread).is_some_and(|t| {
            t.rows.iter().any(|r| matches!(r.kind, RowKind::TurnEnd { .. }))
                && t.rows.iter().any(|r| {
                    matches!(
                        r.kind,
                        RowKind::Permission {
                            decision: Some(PermissionDecision::Allow),
                            ..
                        }
                    )
                })
        })
    })
    .await;
    let before = state.view.cursor().unwrap();
    fixture.daemon.kill().await.unwrap();
    fixture.daemon.wait().await.unwrap();
    until(&mut state, &mut events, |s| {
        s.connection() != ConnectionState::Connected
    })
    .await;
    fixture.daemon = Fixture::spawn(&fixture.binary_dir, &fixture.root, "permission");
    fixture.ready().await;
    until(&mut state, &mut events, |s| {
        s.connection() == ConnectionState::Connected
    })
    .await;
    let created = fixture
        .cli(&[
            "thread",
            "new",
            "--provider",
            "fake",
            "--cwd",
            fixture.root.to_str().unwrap(),
        ])
        .await;
    let other = created["thread"]["thread_id"].as_str().unwrap();
    fixture
        .cli(&["thread", "send", other, "after restart", "--no-follow"])
        .await;
    until(&mut state, &mut events, |s| {
        s.view.cursor().is_some_and(|cursor| cursor > before)
    })
    .await;
    let other_id = serde_json::from_value(created["thread"]["thread_id"].clone()).unwrap();
    until(&mut state, &mut events, |s| {
        s.view
            .thread(other_id)
            .is_some_and(|t| !t.pending_permissions.is_empty())
    })
    .await;
    let request = *state
        .view
        .thread(other_id)
        .unwrap()
        .pending_permissions
        .iter()
        .next()
        .unwrap();
    let tail_after = state.view.cursor().unwrap();
    let mut tail = Command::new(fixture.binary_dir.join("regia"))
        .args(["--json", "--socket"])
        .arg(fixture.socket())
        .args(["events", "tail", "--after", &tail_after.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(tail.stdout.take().unwrap()).lines();
    assert!(state.dispatch_command(UiCommand::RespondPermission {
        command_id: CommandId::new(),
        request_id: request,
        decision: PermissionDecision::Deny,
    }));
    let cli_events = tokio::time::timeout(Duration::from_secs(20), async {
        let mut events = Vec::new();
        loop {
            let line = lines.next_line().await.unwrap().expect("CLI event tail exited");
            let event: EventEnvelope = serde_json::from_str(&line).unwrap();
            let done = event.thread_id == other_id && matches!(event.event.payload, EventPayload::TurnEnd { .. });
            events.push(event);
            if done {
                break events;
            }
        }
    })
    .await
    .expect("CLI event tail timed out");
    tail.kill().await.unwrap();
    assert!(cli_events.iter().any(|e| matches!(e.event.payload, EventPayload::PermissionResolved { request_id, decision: PermissionDecision::Deny } if request_id == request)));
    assert_eq!(cli_events.first().unwrap().host_seq, tail_after + 1);
    assert!(
        cli_events
            .windows(2)
            .all(|pair| pair[0].host_seq + 1 == pair[1].host_seq),
        "CLI event sequence must have no gaps or duplicates"
    );
    until(&mut state, &mut events, |s| {
        s.view.thread(other_id).is_some_and(|t| {
            t.rows.iter().any(|r| matches!(r.kind, RowKind::TurnEnd { .. }))
                && t.rows.iter().any(|r| {
                    matches!(
                        r.kind,
                        RowKind::Permission {
                            decision: Some(PermissionDecision::Deny),
                            ..
                        }
                    )
                })
        })
    })
    .await;
    let cli_thread = fixture.cli(&["thread", "show", other]).await;
    assert_eq!(cli_thread["status"], "idle");
    assert!(state.view.thread(thread).is_some());
    let final_cursor = state.view.cursor().unwrap();
    let sequence: Vec<_> = delivered
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|seq| *seq > baseline && *seq <= final_cursor)
        .collect();
    assert_eq!(sequence.first().copied(), Some(baseline + 1));
    assert_eq!(sequence.last().copied(), Some(final_cursor));
    assert!(
        sequence.windows(2).all(|pair| pair[0] + 1 == pair[1]),
        "desktop stream has gaps or duplicates: {sequence:?}"
    );
    driver.abort();
    forwarder.abort();
}

#[tokio::test]
async fn desktop_retries_same_command_after_lost_rpc_response() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncWriteExt;
    let fixture = Fixture::new("1").await;
    let proxy_path = fixture.root.join("proxy.sock");
    let listener = tokio::net::UnixListener::bind(&proxy_path).unwrap();
    let daemon_socket = fixture.socket();
    let dropped = Arc::new(AtomicBool::new(false));
    let proxy_dropped = dropped.clone();
    let subscriptions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let proxy_subscriptions = subscriptions.clone();
    let sends = Arc::new(std::sync::Mutex::new(Vec::new()));
    let proxy_sends = sends.clone();
    let proxy = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            let target = daemon_socket.clone();
            let dropped = proxy_dropped.clone();
            let subscriptions = proxy_subscriptions.clone();
            let sends = proxy_sends.clone();
            tokio::spawn(async move {
                let Ok(server) = tokio::net::UnixStream::connect(target).await else {
                    return;
                };
                let (client_read, mut client_write) = client.into_split();
                let (server_read, mut server_write) = server.into_split();
                let mut from_client = BufReader::new(client_read).lines();
                let mut from_server = BufReader::new(server_read).lines();
                let mut send_id = None;
                let mut subscription_id = None;
                loop {
                    tokio::select! {
                        line = from_client.next_line() => {
                            let Ok(Some(line)) = line else { break };
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                                if value["method"] == "events.subscribe" { subscription_id = Some(value["id"].clone()); }
                                if value["method"] == "thread.send" {
                                    sends.lock().unwrap().push(value["params"]["command_id"].clone());
                                    if !dropped.load(Ordering::Acquire) { send_id = Some(value["id"].clone()); }
                                }
                            }
                            if server_write.write_all(format!("{line}\n").as_bytes()).await.is_err() { break; }
                        }
                        line = from_server.next_line() => {
                            let Ok(Some(line)) = line else { break };
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
                                && subscription_id.as_ref().is_some_and(|id| value.get("id") == Some(id)) && value.get("result").is_some() {
                                subscriptions.fetch_add(1, Ordering::AcqRel);
                                subscription_id = None;
                            }
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
                                && send_id.as_ref().is_some_and(|id| value.get("id") == Some(id))
                                && !dropped.swap(true, Ordering::AcqRel) { break; }
                            if client_write.write_all(format!("{line}\n").as_bytes()).await.is_err() { break; }
                        }
                    }
                }
            });
        }
    });
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(proxy_path), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some() && s.connection() == ConnectionState::Connected
    })
    .await;
    state
        .commands
        .send(UiCommand::CreateThread {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: regia_protocol::ids::CommandId::new(),
            provider: "fake".into(),
            cwd: fixture.root.display().to_string(),
            title: None,
        })
        .unwrap();
    until(&mut state, &mut events, |s| s.view.selected().is_some()).await;
    let thread_id = state.view.selected().unwrap();
    let command = UiCommand::SendMessage {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id,
        text: "retry once".into(),
    };
    assert!(state.dispatch_command(command.clone()));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            let failed = matches!(&event, UiEvent::CommandFailed { command: failed, .. } if failed == &command);
            state.apply_ui_event(event);
            if failed {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(dropped.load(Ordering::Acquire));
    tokio::time::timeout(Duration::from_secs(20), async {
        while subscriptions.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(sends.lock().unwrap().len(), 1);
    until(&mut state, &mut events, |s| {
        s.connection() == ConnectionState::Connected
    })
    .await;
    assert_eq!(state.retry_command(), Some(command.clone()));
    let command_id = command.command_id().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            let completed = matches!(&event, UiEvent::CommandCompleted { command_id: id } if *id == command_id);
            state.apply_ui_event(event);
            if completed {
                break;
            }
        }
    })
    .await
    .unwrap();
    until(&mut state, &mut events, |s| {
        !s.has_retryable_command()
            && s.view.thread(thread_id).is_some_and(|thread| {
                thread
                    .rows
                    .iter()
                    .any(|row| matches!(row.kind, RowKind::TurnEnd { .. }))
            })
    })
    .await;
    assert_eq!(
        state
            .view
            .thread(thread_id)
            .unwrap()
            .rows
            .iter()
            .filter(|row| matches!(&row.kind, RowKind::UserMessage { text } if text == "retry once"))
            .count(),
        1
    );
    let requests = sends.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    drop(requests);
    driver.abort();
    proxy.abort();
}

#[tokio::test]
async fn desktop_replays_truncated_event_after_daemon_restart() {
    let mut fixture = Fixture::new("1").await;
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(fixture.socket()), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some() && s.connection() == ConnectionState::Connected && s.view.cursor().is_some()
    })
    .await;
    state
        .commands
        .send(UiCommand::CreateThread {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: regia_protocol::ids::CommandId::new(),
            provider: "fake".into(),
            cwd: fixture.root.display().to_string(),
            title: None,
        })
        .unwrap();
    until(&mut state, &mut events, |s| s.view.selected().is_some()).await;
    let thread_id = state.view.selected().unwrap();
    fixture.daemon.kill().await.unwrap();
    fixture.daemon.wait().await.unwrap();
    until_allow_failures(&mut state, &mut events, |s| {
        s.connection() != ConnectionState::Connected
    })
    .await;
    let expected = {
        let mut store = regia_storage::Store::open(fixture.root.join("regia/regia.sqlite3")).unwrap();
        let events = store
            .append(vec![
                regia_storage::NewEvent::new(
                    thread_id,
                    None,
                    1,
                    EventPayload::TextDelta {
                        text: "ordinary before truncation".into(),
                    },
                ),
                regia_storage::NewEvent::new(
                    thread_id,
                    None,
                    2,
                    EventPayload::TextDelta {
                        text: "x".repeat(10 * 1024 * 1024),
                    },
                ),
            ])
            .unwrap();
        assert_eq!(events[1].event.truncated, Some(true));
        events
    };
    fixture.daemon = Fixture::spawn(&fixture.binary_dir, &fixture.root, "1");
    fixture.ready().await;
    let mut replayed = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while replayed.len() < expected.len() {
            let event = events.recv().await.unwrap();
            if let UiEvent::ReceivedNotification {
                notification: regia_desktop::backend::Notification::Event(envelope),
                ..
            } = &event
                && expected.iter().any(|wanted| wanted.host_seq == envelope.host_seq)
            {
                replayed.push((
                    envelope.host_seq,
                    envelope.event.truncated,
                    envelope.event.original_bytes,
                ));
            }
            state.apply_ui_event(event);
        }
    })
    .await
    .unwrap();
    assert_eq!(
        replayed,
        expected
            .iter()
            .map(|event| (event.host_seq, event.event.truncated, event.event.original_bytes))
            .collect::<Vec<_>>()
    );
    let thread = state.view.thread(thread_id).unwrap();
    assert!(thread.rows.iter().any(|row| matches!(
        row.kind,
        RowKind::Truncated {
            original_bytes: Some(_),
            ..
        }
    )));
    assert!(state.dispatch_command(UiCommand::SendMessage {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id,
        text: "after recovery".into(),
    }));
    let mut last_replayed = expected.last().unwrap().host_seq;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            let mut delivered = false;
            if let UiEvent::ReceivedNotification {
                notification: regia_desktop::backend::Notification::Event(envelope),
                ..
            } = &event
            {
                assert_eq!(
                    envelope.host_seq,
                    last_replayed + 1,
                    "duplicate or missing notification after replay"
                );
                last_replayed = envelope.host_seq;
                delivered =
                    matches!(&envelope.event.payload, EventPayload::UserMessage { text } if text == "after recovery");
            }
            state.apply_ui_event(event);
            if delivered {
                break;
            }
        }
    })
    .await
    .unwrap();
    driver.abort();
}

#[tokio::test]
async fn real_daemon_projects_streamed_text() {
    let fixture = Fixture::new("1").await;
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(fixture.socket()), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some() && s.connection() == ConnectionState::Connected && s.view.cursor().is_some()
    })
    .await;
    state
        .commands
        .send(UiCommand::CreateThread {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: regia_protocol::ids::CommandId::new(),
            provider: "fake".into(),
            cwd: fixture.root.display().to_string(),
            title: None,
        })
        .unwrap();
    until(&mut state, &mut events, |s| s.view.selected().is_some()).await;
    let thread = state.view.selected().unwrap();
    assert!(state.dispatch_command(UiCommand::SendMessage {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread,
        text: "hello".into()
    }));
    until(&mut state, &mut events, |s| {
        s.view
            .thread(thread)
            .is_some_and(|t| t.rows.iter().any(|r| matches!(r.kind, RowKind::TurnEnd { .. })))
    })
    .await;
    assert!(
        state
            .view
            .thread(thread)
            .unwrap()
            .rows
            .iter()
            .any(|row| matches!(&row.kind, RowKind::AssistantText { text } if text == "ok"))
    );
    driver.abort();
}

#[tokio::test]
async fn real_daemon_cancels_waiting_permission() {
    let fixture = Fixture::new("permission").await;
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(fixture.socket()), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some() && s.connection() == ConnectionState::Connected && s.view.cursor().is_some()
    })
    .await;
    state
        .commands
        .send(UiCommand::CreateThread {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: regia_protocol::ids::CommandId::new(),
            provider: "fake".into(),
            cwd: fixture.root.display().to_string(),
            title: None,
        })
        .unwrap();
    until(&mut state, &mut events, |s| s.view.selected().is_some()).await;
    let thread = state.view.selected().unwrap();
    assert!(state.dispatch_command(UiCommand::SendMessage {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id: thread,
        text: "cancel me".into()
    }));
    until(&mut state, &mut events, |s| {
        s.view.thread(thread).is_some_and(|t| !t.pending_permissions.is_empty())
    })
    .await;
    assert!(state.dispatch_command(UiCommand::CancelTurn {
        command_id: CommandId::new(),
        thread_id: thread,
        expected_turn_id: state.view.thread(thread).unwrap().active_turn.unwrap(),
    }));
    until(&mut state, &mut events, |s| {
        s.view
            .thread(thread)
            .is_some_and(|t| t.rows.iter().any(|r| matches!(r.kind, RowKind::TurnEnd { .. })))
    })
    .await;
    let thread = state.view.thread(thread).unwrap();
    assert_eq!(
        thread
            .rows
            .iter()
            .filter(|r| matches!(
                r.kind,
                RowKind::TurnEnd {
                    outcome: TurnOutcome::Cancelled,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(thread.pending_permissions.is_empty());
    driver.abort();
}

#[tokio::test]
async fn real_daemon_recovers_interrupted_permission_turn() {
    let mut fixture = Fixture::new("permission").await;
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(fixture.socket()), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some() && s.view.cursor().is_some()
    })
    .await;
    state
        .commands
        .send(UiCommand::CreateThread {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: regia_protocol::ids::CommandId::new(),
            provider: "fake".into(),
            cwd: fixture.root.display().to_string(),
            title: None,
        })
        .unwrap();
    until(&mut state, &mut events, |s| s.view.selected().is_some()).await;
    let thread_id = state.view.selected().unwrap();
    assert!(state.dispatch_command(UiCommand::SendMessage {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        thread_id,
        text: "interrupt me".into(),
    }));
    until(&mut state, &mut events, |s| {
        s.view
            .thread(thread_id)
            .is_some_and(|t| !t.pending_permissions.is_empty())
    })
    .await;
    fixture.daemon.kill().await.unwrap();
    fixture.daemon.wait().await.unwrap();
    until(&mut state, &mut events, |s| {
        s.connection() != ConnectionState::Connected
    })
    .await;
    fixture.daemon = Fixture::spawn(&fixture.binary_dir, &fixture.root, "permission");
    fixture.ready().await;
    until(&mut state, &mut events, |s| {
        s.view.thread(thread_id).is_some_and(|t| {
            t.rows.iter().any(|r| {
                matches!(
                    r.kind,
                    RowKind::TurnEnd {
                        outcome: TurnOutcome::Interrupted,
                        ..
                    }
                )
            })
        })
    })
    .await;
    let thread = state.view.thread(thread_id).unwrap();
    assert!(thread.pending_permissions.is_empty());
    assert_eq!(
        thread
            .rows
            .iter()
            .filter(|r| matches!(
                r.kind,
                RowKind::TurnEnd {
                    outcome: TurnOutcome::Interrupted,
                    ..
                }
            ))
            .count(),
        1
    );
    driver.abort();
}

#[tokio::test]
async fn desktop_retries_create_with_same_id_after_lost_response() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    let fixture = Fixture::new("1").await;
    let proxy_path = fixture.root.join("create-proxy.sock");
    let listener = tokio::net::UnixListener::bind(&proxy_path).unwrap();
    let target = fixture.socket();
    let dropped = Arc::new(AtomicBool::new(false));
    let subscriptions = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let proxy_dropped = dropped.clone();
    let proxy_subscriptions = subscriptions.clone();
    let proxy_requests = requests.clone();
    let proxy = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let target = target.clone();
            let dropped = proxy_dropped.clone();
            let subscriptions = proxy_subscriptions.clone();
            let requests = proxy_requests.clone();
            tokio::spawn(async move {
                let Ok(server) = tokio::net::UnixStream::connect(target).await else {
                    return;
                };
                let (client_read, mut client_write) = client.into_split();
                let (server_read, mut server_write) = server.into_split();
                let mut from_client = BufReader::new(client_read).lines();
                let mut from_server = BufReader::new(server_read).lines();
                let mut create_id = None;
                let mut subscription_id = None;
                loop {
                    tokio::select! {
                        line = from_client.next_line() => {
                            let Ok(Some(line)) = line else { break };
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                                if value["method"] == "events.subscribe" { subscription_id = Some(value["id"].clone()); }
                                if value["method"] == "thread.create" {
                                    requests.lock().unwrap().push(value["params"]["command_id"].clone());
                                    if !dropped.load(Ordering::Acquire) { create_id = Some(value["id"].clone()); }
                                }
                            }
                            if server_write.write_all(format!("{line}\n").as_bytes()).await.is_err() { break; }
                        }
                        line = from_server.next_line() => {
                            let Ok(Some(line)) = line else { break };
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                                if subscription_id.as_ref().is_some_and(|id| value.get("id") == Some(id)) && value.get("result").is_some() {
                                    subscriptions.fetch_add(1, Ordering::AcqRel);
                                    subscription_id = None;
                                }
                                if create_id.as_ref().is_some_and(|id| value.get("id") == Some(id)) && !dropped.swap(true, Ordering::AcqRel) { break; }
                            }
                            if client_write.write_all(format!("{line}\n").as_bytes()).await.is_err() { break; }
                        }
                    }
                }
            });
        }
    });
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(proxy_path), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend.clone(), commands, notifications, connection, tx));
    until(&mut state, &mut events, |s| {
        s.hello.is_some() && s.connection() == ConnectionState::Connected
    })
    .await;
    let command = UiCommand::CreateThread {
        model: None,
        effort: None,
        permission_mode: None,
        command_id: CommandId::new(),
        provider: "fake".into(),
        cwd: fixture.root.display().to_string(),
        title: None,
    };
    assert!(state.dispatch_command(command.clone()));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            let failed = matches!(&event, UiEvent::CommandFailed { command: failed, .. } if failed == &command);
            state.apply_ui_event(event);
            if failed {
                break;
            }
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while subscriptions.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(dropped.load(Ordering::Acquire));
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(state.retry_command(), Some(command.clone()));
    let id = command.command_id().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            let created = matches!(&event, UiEvent::ThreadCreated(_));
            let completed = matches!(&event, UiEvent::CommandCompleted { command_id } if *command_id == id);
            state.apply_ui_event(event);
            if created {
                break;
            }
            if completed {
                continue;
            }
        }
    })
    .await
    .unwrap();
    let threads = backend.list_threads().await.unwrap();
    assert_eq!(threads.threads.len(), 1);
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], recorded[1]);
    drop(recorded);
    driver.abort();
    proxy.abort();
}

#[tokio::test]
async fn subscription_is_drained_while_health_probe_is_blocked() {
    use regia_desktop::backend::Notification;
    use tokio::io::AsyncWriteExt;
    let fixture = Fixture::new("1").await;
    let socket = fixture.root.join("probe.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let mut subscribed = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            let id = &request["id"];
            let response = match request["method"].as_str().unwrap() {
                "hello" => {
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocol":{"major":0,"minor":3},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":["targeted_cancel"]}})
                }
                "daemon.status" if !subscribed => {
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"host_id":"00000000-0000-0000-0000-000000000001","daemon_version":"test","pid":1,"started_ms":0,"last_host_seq":0,"running_threads":0}})
                }
                "events.subscribe" => {
                    subscribed = true;
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"after_host_seq":0,"replayed":0,"subscription_id":1}})
                }
                "daemon.status" => {
                    let event = serde_json::json!({"jsonrpc":"2.0","method":"event","params":{"subscription_id":1,"host_seq":1,"thread_id":"00000000-0000-0000-0000-000000000002","thread_seq":1,"ts_ms":0,"event":{"type":"text_delta","text":"while probing"}}});
                    writer.write_all(format!("{event}\n").as_bytes()).await.unwrap();
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                method => panic!("unexpected method: {method}"),
            };
            writer.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        }
    });
    let backend = RealBackend::with_transport(Transport::Unix(socket), false);
    let mut notifications = backend.ordered_notifications();
    let params = regia_protocol::methods::HelloParams {
        protocol: regia_protocol::ProtocolVersion::CURRENT,
        client_name: "test".into(),
        client_version: "test".into(),
    };
    backend.hello(params).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(received) = notifications.recv().await
                && matches!(received.notification, Notification::Event(ref event) if event.host_seq == 1)
            {
                break;
            }
        }
    })
    .await
    .expect("subscription must be consumed while the status RPC is blocked");
    server.abort();
}

#[tokio::test]
async fn recovered_generation_is_ordered_when_connection_watch_coalesces() {
    use regia_desktop::backend::Notification;
    use tokio::io::AsyncWriteExt;
    let fixture = Fixture::new("1").await;
    let socket = fixture.root.join("recovery-watch.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (disconnect, mut disconnect_wait) = tokio::sync::oneshot::channel();
    let (allow_ack, mut ack_wait) = tokio::sync::oneshot::channel();
    let (reconnected, reconnected_wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut attempt = 0;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = socket.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = &request["id"];
                let response = match request["method"].as_str().unwrap() {
                    "hello" => {
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocol":{"major":0,"minor":3},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":["targeted_cancel"]}})
                    }
                    "daemon.status" => {
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"host_id":"00000000-0000-0000-0000-000000000001","daemon_version":"test","pid":1,"started_ms":0,"last_host_seq":0,"running_threads":0}})
                    }
                    "events.subscribe" => {
                        if attempt == 1 {
                            (&mut ack_wait).await.unwrap();
                        }
                        let response = serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"after_host_seq":0,"replayed":0,"subscription_id":1}});
                        writer.write_all(format!("{response}\n").as_bytes()).await.unwrap();
                        if attempt == 0 {
                            attempt += 1;
                            (&mut disconnect_wait).await.unwrap();
                            break;
                        }
                        reconnected.send(()).unwrap();
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                    method => panic!("unexpected method: {method}"),
                };
                writer.write_all(format!("{response}\n").as_bytes()).await.unwrap();
            }
        }
    });
    let backend = RealBackend::with_transport(Transport::Unix(socket), false);
    let mut notifications = backend.ordered_notifications();
    let mut connection = backend.connection();
    backend
        .hello(regia_protocol::methods::HelloParams {
            protocol: regia_protocol::ProtocolVersion::CURRENT,
            client_name: "test".into(),
            client_version: "test".into(),
        })
        .await
        .unwrap();
    disconnect.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), connection.wait_for(|s| !s.is_online()))
        .await
        .unwrap()
        .unwrap();
    allow_ack.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), reconnected_wait)
        .await
        .expect("second subscription was not acknowledged")
        .expect("test server stopped");
    tokio::time::timeout(Duration::from_secs(5), connection.wait_for(|s| s.is_online()))
        .await
        .unwrap()
        .unwrap();
    let mut recovered = Vec::new();
    while let Ok(received) = notifications.try_recv() {
        if let Notification::Recovered(generation) = received.notification {
            recovered.push(generation);
        }
    }
    assert_eq!(recovered, vec![1, 2]);
    server.abort();
}

#[tokio::test]
async fn initial_subscription_recovers_metadata_after_startup_reads_fail() {
    use regia_protocol::methods::{THREAD_CREATE, ThreadCreateParams, ThreadCreateResult};
    let mut fixture = Fixture::new("1").await;
    let client = regia_client::Client::new(Transport::Unix(fixture.socket()));
    let created: ThreadCreateResult = client
        .request(
            THREAD_CREATE,
            &ThreadCreateParams {
                model: None,
                effort: None,
                permission_mode: None,
                command_id: CommandId::new(),
                provider: "fake".into(),
                cwd: fixture.root.display().to_string(),
                title: None,
            },
        )
        .await
        .unwrap();
    drop(client);
    fixture.daemon.kill().await.unwrap();
    fixture.daemon.wait().await.unwrap();
    let backend: Arc<dyn Backend> = Arc::new(RealBackend::with_transport(Transport::Unix(fixture.socket()), false));
    let notifications = backend.ordered_notifications();
    let connection = backend.connection();
    let (mut state, commands) = AppState::new(backend.clone());
    let (tx, mut events) = mpsc::unbounded_channel();
    let driver = tokio::spawn(run_driver(backend, commands, notifications, connection, tx));
    let mut failures = std::collections::HashSet::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while failures.len() < 3 {
            let event = events.recv().await.unwrap();
            if let UiEvent::ActionFailed { hint, .. } = &event
                && ["hello", "refresh_threads", "providers"].contains(hint)
            {
                failures.insert(*hint);
            }
            state.apply_ui_event(event);
        }
    })
    .await
    .expect("initial hello and metadata reads must all fail before daemon startup");
    fixture.daemon = Fixture::spawn(&fixture.binary_dir, &fixture.root, "1");
    fixture.ready().await;
    until_allow_failures(&mut state, &mut events, |state| {
        state.connection() == ConnectionState::Connected
            && state
                .view
                .threads()
                .iter()
                .any(|thread| thread.info.thread_id == created.thread.thread_id)
            && state
                .providers
                .iter()
                .any(|provider| provider.id == "fake" && provider.available)
    })
    .await;
    driver.abort();
}
