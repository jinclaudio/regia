#[path = "../../regia-daemon/src/server.rs"]
mod server;
use regia_core::Core;
use regia_providers::fake::{FakeAdapter, FakePlan};
use serde_json::Value;
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UnixListener,
    process::Command,
    sync::watch,
};
use tokio_util::task::TaskTracker;

async fn cli(socket: &std::path::Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_regia"))
        .arg("--json")
        .arg("--socket")
        .arg(socket)
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}
#[tokio::test]
async fn fake_provider_conversation_and_tail() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let core = Arc::new(
        Core::open(
            dir.path().join("db"),
            vec![Arc::new(FakeAdapter::new().with_plan(FakePlan::text("hello")))],
        )
        .await
        .unwrap(),
    );
    let socket = dir.path().join("socket");
    let listener = UnixListener::bind(&socket).unwrap();
    let (shutdown, mut shutdown_rx) = watch::channel(false);
    let server = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.unwrap();
                    let core = core.clone(); let shutdown = shutdown.clone();
                    tasks.spawn(async move { let _ = server::connection_tracked(stream, core, shutdown, 0, TaskTracker::new()).await; });
                }
                _ = shutdown_rx.changed() => break,
            }
        }
    });
    let workspace = cli(
        &socket,
        &["workspace", "new", dir.path().to_str().unwrap(), "--name", "Example"],
    )
    .await;
    assert_eq!(workspace["name"], "Example");
    let listed = cli(&socket, &["workspace", "list"]).await;
    assert_eq!(listed["workspaces"].as_array().unwrap().len(), 1);
    let from_workspace = cli(
        &socket,
        &["thread", "new", "--provider", "fake", "--workspace", "Example"],
    )
    .await;
    assert_eq!(from_workspace["thread"]["workspace_id"], workspace["workspace_id"]);
    assert_eq!(
        from_workspace["thread"]["cwd"],
        std::fs::canonicalize(dir.path()).unwrap().to_str().unwrap()
    );
    let created = cli(
        &socket,
        &[
            "thread",
            "new",
            "--title",
            "--provider",
            "--provider",
            "fake",
            "--cwd",
            dir.path().to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(created["thread"]["title"], "--provider");
    let id = created["thread"]["thread_id"].as_str().unwrap();
    let uppercase_id = id.to_uppercase();
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(env!("CARGO_BIN_EXE_regia"))
            .args([
                "--json",
                "--socket",
                socket.to_str().unwrap(),
                "thread",
                "send",
                &uppercase_id,
                "--",
                "--no-follow",
            ])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let lines: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(lines.iter().any(|v| v["event"]["type"] == "text_delta"));
    assert!(lines.iter().any(|v| v["event"]["type"] == "turn_end"));
    assert!(
        lines
            .iter()
            .any(|v| v["event"]["type"] == "user_message" && v["event"]["text"] == "--no-follow")
    );
    let mut tail = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args([
            "--json",
            "--socket",
            socket.to_str().unwrap(),
            "events",
            "tail",
            "--after",
            "0",
            "--thread",
            &uppercase_id,
        ])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(tail.stdout.take().unwrap()).lines();
    let event: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(5), reader.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(event["thread_id"], id);
    tail.kill().await.unwrap();
    let bridge = r#"import os, select, socket, sys
assert sys.argv[2] == '--json' and sys.argv[3] == 'literal;value'
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
while True:
    ready, _, _ = select.select([0, s], [], [])
    for source in ready:
        data = os.read(0, 65536) if source == 0 else s.recv(65536)
        if not data: sys.exit(0)
        if source == 0: s.sendall(data)
        else: os.write(1, data)
"#;
    let argv_output = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args([
            "--json",
            "--connect-argv",
            "python3",
            "--connect-argv",
            "-u",
            "--connect-argv",
            "-c",
            "--connect-argv",
            bridge,
            "--connect-argv",
            socket.to_str().unwrap(),
            "--connect-argv",
            "--json",
            "--connect-argv",
            "literal;value",
            "daemon",
            "status",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        argv_output.status.success(),
        "{}",
        String::from_utf8_lossy(&argv_output.stderr)
    );
    assert!(serde_json::from_slice::<Value>(&argv_output.stdout).unwrap()["host_id"].is_string());
    cli(&socket, &["daemon", "stop"]).await;
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn large_control_events_preserve_follow_and_permission() {
    const CHILD: &str = "REGIA_CONTROL_LIMIT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "large_control_events_preserve_follow_and_permission",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("REGIA_MAX_EVENT_BYTES", "1024")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use regia_providers::fake::TurnBehavior;
    use serde_json::json;
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let plan = FakePlan::permission("shell", json!({"large":"x".repeat(2048)}))
        .with_behavior(TurnBehavior::CompleteWithReason("y".repeat(2048)));
    let core = Arc::new(
        Core::open(
            dir.path().join("db"),
            vec![Arc::new(FakeAdapter::new().with_plan(plan))],
        )
        .await
        .unwrap(),
    );
    let socket = dir.path().join("socket");
    let listener = UnixListener::bind(&socket).unwrap();
    let (shutdown, _) = watch::channel(false);
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let core = core.clone();
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                let _ = server::connection_tracked(stream, core, shutdown, 0, TaskTracker::new()).await;
            });
        }
    });
    let created = cli(
        &socket,
        &[
            "thread",
            "new",
            "--provider",
            "fake",
            "--cwd",
            dir.path().to_str().unwrap(),
        ],
    )
    .await;
    let id = created["thread"]["thread_id"].as_str().unwrap();
    let mut follow = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args([
            "--json",
            "--socket",
            socket.to_str().unwrap(),
            "thread",
            "send",
            id,
            "hello",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(follow.stdout.take().unwrap()).lines();
    let permission = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("CLI ended before permission");
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["event"]["type"] == "permission_request" {
                break value;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(permission["event"]["truncated"], true);
    let request_id = permission["event"]["request_id"].as_str().unwrap();
    let response = cli(&socket, &["permission", "respond", id, request_id, "allow"]).await;
    assert_eq!(response["request_id"], request_id);
    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("CLI ended before turn_end");
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["event"]["type"] == "turn_end" {
                break value;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(end["event"]["outcome"], "completed");
    assert_eq!(end["event"]["truncated"], true);
    assert!(end["event"]["original_bytes"].as_u64().unwrap() > 2048);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), follow.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    server.abort();
}
