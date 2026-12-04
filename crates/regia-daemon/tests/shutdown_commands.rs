use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

type Lines = tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>;

async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, value: &Value) {
    writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
}
async fn next(lines: &mut Lines) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).unwrap()
}
fn spawn(root: &Path) -> Child {
    let mut paths = vec![root.to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    Command::new(env!("CARGO_BIN_EXE_regiad"))
        .arg("serve")
        .env("XDG_RUNTIME_DIR", root)
        .env("XDG_STATE_HOME", root)
        .env_remove("REGIA_FAKE_PROVIDER")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}
async fn connect(root: &Path, daemon: &mut Child) -> (tokio::net::unix::OwnedWriteHalf, Lines) {
    let stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(stream) = UnixStream::connect(root.join("regia/regiad.sock")).await {
                break stream;
            }
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    send(&mut write, &json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    assert!(next(&mut lines).await.get("result").is_some());
    (write, lines)
}
async fn terminate(daemon: &mut Child) {
    let pid = rustix::process::Pid::from_raw(i32::try_from(daemon.id().unwrap()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(15), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn verify_shutdown_replay(hold_init: bool) {
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let marker = root.path().join("waiting");
    let script_path = root.path().join("server.py");
    let fixture = include_str!("../../regia-providers/tests/fixtures/codex/scripted_app_server.py");
    let (needle, replacement) = if hold_init {
        let needle = "            if method == \"initialize\":";
        (
            needle,
            format!(
                "{needle}\n                open({:?}, 'w').close()\n                while True: time.sleep(1)",
                marker.to_str().unwrap()
            ),
        )
    } else {
        let needle =
            "        respond(request_id, {\"turn\": {\"id\": turn_id, \"status\": \"inProgress\", \"items\": []}})";
        (
            needle,
            format!(
                "        open({:?}, 'w').close()\n        while True: time.sleep(1)\n{needle}",
                marker.to_str().unwrap()
            ),
        )
    };
    assert!(fixture.contains(needle));
    std::fs::write(&script_path, fixture.replace(needle, &replacement)).unwrap();
    let config = root.path().join("script.json");
    std::fs::write(&config, r#"{"turns":[{"frames":[{"end":"completed"}]}]}"#).unwrap();
    let launcher = root.path().join("codex");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' --script '{}' \"$@\"\n",
            script_path.display(),
            config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = spawn(root.path());
    let (mut write, mut lines) = connect(root.path(), &mut daemon).await;
    let create = json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"codex","cwd":root.path()}});
    send(&mut write, &create).await;
    let request = if hold_init {
        create
    } else {
        let response = next(&mut lines).await;
        let thread = response["result"]["thread"]["thread_id"].clone();
        assert!(thread.is_string(), "create failed: {response}");
        json!({"jsonrpc":"2.0","id":3,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"held"}})
    };
    if !hold_init {
        send(&mut write, &request).await;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while !marker.exists() {
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    terminate(&mut daemon).await;
    let mut restarted = spawn(root.path());
    let (mut write, mut lines) = connect(root.path(), &mut restarted).await;
    send(&mut write, &request).await;
    let response = next(&mut lines).await;
    if hold_init {
        assert_eq!(response["error"]["data"]["kind"], "shutting_down", "{response}");
    } else {
        assert_eq!(
            response["error"]["data"]["params"]["reason"], "command_outcome_unknown",
            "unconfirmed send must remain unknown: {response}"
        );
        send(&mut write, &json!({"jsonrpc":"2.0","id":4,"method":"events.page","params":{"thread_id":request["params"]["thread_id"],"from_seq":0,"limit":100}})).await;
        let page = next(&mut lines).await;
        assert!(
            page["result"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["turn_id"].is_null()),
            "unconfirmed send created a turn: {page}"
        );
    }
    send(&mut write, &request).await;
    assert_eq!(next(&mut lines).await, response);
    terminate(&mut restarted).await;
}

#[tokio::test]
async fn interrupted_initialize_replays_known_error_after_restart() {
    verify_shutdown_replay(true).await;
}

#[tokio::test]
async fn unconfirmed_turn_start_remains_unknown_after_restart() {
    verify_shutdown_replay(false).await;
}

#[tokio::test]
async fn rejected_codex_start_replays_error_without_a_turn() {
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let script_path = root.path().join("server.py");
    let fixture = include_str!("../../regia-providers/tests/fixtures/codex/scripted_app_server.py");
    let original = "fail(request_id, -32000, \"scripted turn start failure\")";
    assert!(fixture.contains(original));
    std::fs::write(
        &script_path,
        fixture.replace(original, "fail(request_id, -32000, \"turn already in progress\")"),
    )
    .unwrap();
    let config = root.path().join("script.json");
    std::fs::write(&config, r#"{"turns":[{"start_error":true}]}"#).unwrap();
    let launcher = root.path().join("codex");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' --script '{}' \"$@\"\n",
            script_path.display(),
            config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = spawn(root.path());
    let (mut write, mut lines) = connect(root.path(), &mut daemon).await;
    send(&mut write, &json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"codex","cwd":root.path()}})).await;
    let created = next(&mut lines).await;
    let thread = created["result"]["thread"]["thread_id"].clone();
    assert!(thread.is_string(), "{created}");
    let request = json!({"jsonrpc":"2.0","id":3,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"rejected"}});
    send(&mut write, &request).await;
    let first = next(&mut lines).await;
    assert_eq!(first["error"]["data"]["kind"], "turn_in_progress", "{first}");
    send(&mut write, &request).await;
    let second = next(&mut lines).await;
    assert_eq!(first["error"], second["error"]);
    send(
        &mut write,
        &json!({"jsonrpc":"2.0","id":4,"method":"events.page","params":{"thread_id":thread,"from_seq":0,"limit":100}}),
    )
    .await;
    let page = next(&mut lines).await;
    let events = page["result"]["events"].as_array().expect("events page");
    assert!(
        events.iter().all(|event| event["turn_id"].is_null()),
        "rejected turn persisted events: {events:?}"
    );
    terminate(&mut daemon).await;
}

#[tokio::test]
async fn shutdown_waits_for_explicit_rejection_and_replays_it_without_a_turn() {
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let waiting = root.path().join("waiting");
    let release = root.path().join("release");
    let script_path = root.path().join("server.py");
    let fixture = include_str!("../../regia-providers/tests/fixtures/codex/scripted_app_server.py");
    let needle =
        "        respond(request_id, {\"turn\": {\"id\": turn_id, \"status\": \"inProgress\", \"items\": []}})";
    assert!(fixture.contains(needle));
    let replacement = format!(
        "        open({:?}, 'w').close()\n        while not os.path.exists({:?}): time.sleep(0.01)\n        fail(request_id, -32000, 'turn already in progress')\n        return\n{needle}",
        waiting.to_str().unwrap(),
        release.to_str().unwrap()
    );
    std::fs::write(&script_path, fixture.replace(needle, &replacement)).unwrap();
    let config = root.path().join("script.json");
    std::fs::write(&config, r#"{"turns":[{}]}"#).unwrap();
    let launcher = root.path().join("codex");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' --script '{}' \"$@\"\n",
            script_path.display(),
            config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = spawn(root.path());
    let (mut write, mut lines) = connect(root.path(), &mut daemon).await;
    send(&mut write, &json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"codex","cwd":root.path()}})).await;
    let created = next(&mut lines).await;
    let thread = created["result"]["thread"]["thread_id"].clone();
    assert!(thread.is_string(), "{created}");
    let request = json!({"jsonrpc":"2.0","id":3,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"held"}});
    send(&mut write, &request).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !waiting.exists() {
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pid = rustix::process::Pid::from_raw(i32::try_from(daemon.id().unwrap()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while lines.next_line().await.unwrap().is_some() {}
    })
    .await
    .unwrap();
    std::fs::write(&release, "").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(15), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let mut daemon = spawn(root.path());
    let (mut write, mut lines) = connect(root.path(), &mut daemon).await;
    send(&mut write, &request).await;
    let response = next(&mut lines).await;
    assert_eq!(response["error"]["data"]["kind"], "turn_in_progress", "{response}");
    send(
        &mut write,
        &json!({"jsonrpc":"2.0","id":4,"method":"events.page","params":{"thread_id":thread,"from_seq":0,"limit":100}}),
    )
    .await;
    let page = next(&mut lines).await;
    assert!(
        page["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["turn_id"].is_null()),
        "rejected send created a turn: {page}"
    );
    send(&mut write, &request).await;
    assert_eq!(next(&mut lines).await, response);
    terminate(&mut daemon).await;
}

#[tokio::test]
async fn repeated_native_turn_id_is_rejected_without_new_user_event() {
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let script_path = root.path().join("server.py");
    std::fs::write(
        &script_path,
        include_str!("../../regia-providers/tests/fixtures/codex/scripted_app_server.py"),
    )
    .unwrap();
    let config = root.path().join("script.json");
    std::fs::write(&config, r#"{"turns":[{"match":"first","turnId":"same-native","frames":[]},{"match":"second","turnId":"same-native","frames":[]}]}"#).unwrap();
    let launcher = root.path().join("codex");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' --script '{}' \"$@\"\n",
            script_path.display(),
            config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = spawn(root.path());
    let (mut write, mut lines) = connect(root.path(), &mut daemon).await;
    send(&mut write, &json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"codex","cwd":root.path()}})).await;
    let created = next(&mut lines).await;
    let thread = created["result"]["thread"]["thread_id"].clone();
    assert!(thread.is_string(), "{created}");
    send(&mut write, &json!({"jsonrpc":"2.0","id":3,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"first"}})).await;
    let first = next(&mut lines).await;
    assert!(first.get("result").is_some(), "{first}");
    let page_request =
        json!({"jsonrpc":"2.0","id":4,"method":"events.page","params":{"thread_id":thread,"from_seq":0,"limit":100}});
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            send(&mut write, &page_request).await;
            let page = next(&mut lines).await;
            if page["result"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"]["type"] == "turn_end")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let second = json!({"jsonrpc":"2.0","id":5,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"second"}});
    send(&mut write, &second).await;
    let response = next(&mut lines).await;
    assert_eq!(response["error"]["data"]["kind"], "turn_in_progress", "{response}");
    send(&mut write, &second).await;
    assert_eq!(next(&mut lines).await, response);
    send(&mut write, &page_request).await;
    let page = next(&mut lines).await;
    let messages: Vec<_> = page["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"]["type"] == "user_message")
        .collect();
    assert_eq!(messages.len(), 1, "duplicate ID persisted another message: {page}");
    terminate(&mut daemon).await;
}
