use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[tokio::test]
async fn duplicate_instance_and_pipe_hello_shutdown() {
    // Scenarios: 重复启动, 经管道连接.
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let binary = env!("CARGO_BIN_EXE_regiad");
    let configure = |command: &mut Command| {
        command
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_STATE_HOME", root.path())
            .env("REGIA_FAKE_PROVIDER", "1");
    };
    let mut serve = Command::new(binary);
    configure(&mut serve);
    let mut daemon = serve
        .arg("serve")
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let socket = root.path().join("regia/regiad.sock");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if tokio::net::UnixStream::connect(&socket).await.is_ok() {
                break;
            }
            assert!(daemon.try_wait().unwrap().is_none(), "daemon exited before binding");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut duplicate = Command::new(binary);
    configure(&mut duplicate);
    let result = duplicate.arg("serve").kill_on_drop(true).output().await.unwrap();
    assert!(!result.status.success());
    // Scenario: 并发请求后立即 EOF，经 stdio 桥接。
    let mut pipe_command = Command::new(binary);
    configure(&mut pipe_command);
    let mut pipe = pipe_command
        .arg("connect")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe_input = pipe.stdin.take().unwrap();
    pipe_input.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"protocol\":{\"major\":0,\"minor\":1},\"client_name\":\"test\",\"client_version\":\"1\"}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"daemon.status\"}\n").await.unwrap();
    drop(pipe_input);
    let output = tokio::time::timeout(Duration::from_secs(10), pipe.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[1]["id"], 2);
    assert!(replies.iter().all(|reply| reply.get("result").is_some()));
    let mut connect = Command::new(binary);
    configure(&mut connect);
    let mut client = connect
        .arg("connect")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    let mut lines = BufReader::new(client.stdout.take().unwrap()).lines();
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}});
    input.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
    let response: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(response["id"], 1);
    assert!(response.get("result").is_some());
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"daemon.shutdown\"}\n")
        .await
        .unwrap();
    let response: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(response["id"], 2);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), client.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    drop(input);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!socket.exists());
}

#[tokio::test]
async fn sigkill_running_turn_recovers_interrupted_after_restart() {
    // Scenario: 强制结束 daemon.
    recovery_after_signal(false).await;
}

#[tokio::test]
async fn sigterm_interrupts_running_turn_before_exit() {
    // Scenario: 停止时有运行中回合.
    recovery_after_signal(true).await;
}

async fn recovery_after_signal(graceful: bool) {
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let binary = env!("CARGO_BIN_EXE_regiad");
    let spawn = || {
        let mut command = Command::new(binary);
        command
            .arg("serve")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_STATE_HOME", root.path())
            .env("REGIA_FAKE_PROVIDER", "permission")
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.spawn().unwrap()
    };
    async fn connect(path: &std::path::Path, child: &mut tokio::process::Child) -> tokio::net::UnixStream {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(stream) = tokio::net::UnixStream::connect(path).await {
                    break stream;
                }
                assert!(child.try_wait().unwrap().is_none());
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }
    async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, value: Value) {
        writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
    }
    async fn next(reader: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>) -> Value {
        serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(10), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }
    async fn hello(
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        reader: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    ) {
        send(writer, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
        assert_eq!(next(reader).await["id"], 1);
    }
    let socket = root.path().join("regia/regiad.sock");
    let mut daemon = spawn();
    let (read, mut write) = connect(&socket, &mut daemon).await.into_split();
    let mut lines = BufReader::new(read).lines();
    hello(&mut write, &mut lines).await;
    send(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"fake","cwd":root.path()}})).await;
    let thread = next(&mut lines).await["result"]["thread"]["thread_id"].clone();
    assert!(thread.is_string());
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":3,"method":"events.subscribe","params":{}}),
    )
    .await;
    assert_eq!(next(&mut lines).await["id"], 3);
    send(&mut write, json!({"jsonrpc":"2.0","id":4,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"hello"}})).await;
    loop {
        let event = next(&mut lines).await;
        if event["params"]["event"]["type"] == "permission_request" {
            break;
        }
    }
    if graceful {
        let pid = rustix::process::Pid::from_raw(i32::try_from(daemon.id().unwrap()).unwrap()).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), daemon.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    } else {
        daemon.start_kill().unwrap();
        daemon.wait().await.unwrap();
    }
    let mut restarted = spawn();
    let (read, mut write) = connect(&socket, &mut restarted).await.into_split();
    let mut lines = BufReader::new(read).lines();
    hello(&mut write, &mut lines).await;
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":5,"method":"thread.get","params":{"thread_id":thread}}),
    )
    .await;
    assert_eq!(next(&mut lines).await["result"]["status"], "interrupted");
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":6,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    let mut interrupted = false;
    loop {
        let event = next(&mut lines).await;
        if event["method"] == "replay_complete" {
            break;
        }
        if event["params"]["event"]["type"] == "turn_end" && event["params"]["event"]["outcome"] == "interrupted" {
            interrupted = true;
        }
    }
    assert!(interrupted);
    send(&mut write, json!({"jsonrpc":"2.0","id":7,"method":"daemon.shutdown"})).await;
    assert_eq!(next(&mut lines).await["id"], 7);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), restarted.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn daemon_sigterm_reaps_provider_process_group() {
    // Scenario: 停止时有运行中回合，Provider 孙进程不残留.
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let script_path = root.path().join("claude");
    let pid_path = root.path().join("pids");
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Ok(pids) = std::fs::read_to_string(&self.0)
                && let Some(pid) = pids
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse().ok())
                    .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
    }
    let _cleanup = Cleanup(pid_path.clone());
    let script = r##"#!/usr/bin/python3
import json,os,signal,subprocess,sys
child = subprocess.Popen([sys.executable, '-c', 'import signal,time; signal.signal(signal.SIGTERM,signal.SIG_IGN); print("ready",flush=True); signal.pause()'], stdout=subprocess.PIPE, text=True)
assert child.stdout.readline().strip() == 'ready'
with open(os.environ['REGIA_TEST_PID_FILE'], 'w') as f: f.write(str(os.getpid()) + ' ' + str(child.pid))
print(json.dumps({'type':'system','subtype':'init','session_id':str(os.getpid())}),flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if message.get('type') == 'control_request' and message.get('request', {}).get('subtype') == 'interrupt':
        with open(os.environ['REGIA_TEST_PID_FILE'] + '.interrupt', 'w') as f: f.write('received')
"##;
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![root.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_regiad"))
        .arg("serve")
        .env("XDG_RUNTIME_DIR", root.path())
        .env("XDG_STATE_HOME", root.path())
        .env_remove("REGIA_FAKE_PROVIDER")
        .env("REGIA_TEST_PID_FILE", &pid_path)
        .env("PATH", std::env::join_paths(paths).unwrap())
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let socket = root.path().join("regia/regiad.sock");
    let stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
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
    async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, value: Value) {
        writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
    }
    async fn next(reader: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>) -> Value {
        serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(10), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }
    send(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    next(&mut lines).await;
    send(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"claude-code","cwd":root.path()}})).await;
    let thread = next(&mut lines).await["result"]["thread"]["thread_id"].clone();
    assert!(thread.is_string());
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":3,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    let mut subscribed = false;
    let mut ready = false;
    while !subscribed || !ready {
        let event = next(&mut lines).await;
        if event["id"] == 3 {
            subscribed = true;
        }
        if event["params"]["event"]["type"] == "native_session_assigned" {
            ready = true;
        }
    }
    let pids: Vec<i32> = std::fs::read_to_string(&pid_path)
        .unwrap()
        .split_whitespace()
        .map(|x| x.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    send(&mut write, json!({"jsonrpc":"2.0","id":4,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"hold"}})).await;
    loop {
        let event = next(&mut lines).await;
        if event["id"] == 4 {
            assert!(event.get("result").is_some());
            break;
        }
    }
    send(&mut write, json!({"jsonrpc":"2.0","id":5,"method":"turn.cancel","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread}})).await;
    let interrupt_path = root.path().join("pids.interrupt");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !interrupt_path.exists() {
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pid = rustix::process::Pid::from_raw(i32::try_from(daemon.id().unwrap()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!std::path::Path::new(&format!("/proc/{}", pids[0])).exists());
    let descendant = std::path::PathBuf::from(format!("/proc/{}", pids[1]));
    tokio::time::timeout(Duration::from_secs(3), async {
        while descendant.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("grandchild still exists: {}", pids[1]));
    let thread_id: regia_protocol::ThreadId = serde_json::from_value(thread).unwrap();
    let store = regia_storage::Store::open(root.path().join("regia/regia.sqlite3")).unwrap();
    assert_eq!(
        store.thread(thread_id).unwrap().unwrap().status,
        regia_protocol::methods::ThreadStatus::Interrupted
    );
    std::fs::remove_file(pid_path).unwrap();
}

#[tokio::test]
async fn disconnected_command_finishes_and_retry_replays_codex_result() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let script_path = root.path().join("server.py");
    let fixture = include_str!("../../regia-providers/tests/fixtures/codex/scripted_app_server.py");
    let needle =
        "        respond(request_id, {\"turn\": {\"id\": turn_id, \"status\": \"inProgress\", \"items\": []}})";
    assert!(fixture.contains(needle));
    let replacement = format!(
        "        open({:?}, 'w').close()\n        while not os.path.exists({:?}): time.sleep(0.01)\n{needle}",
        root.path().join("waiting").to_str().unwrap(),
        root.path().join("release").to_str().unwrap()
    );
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
    let mut paths = vec![root.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_regiad"))
        .arg("serve")
        .env("XDG_RUNTIME_DIR", root.path())
        .env("XDG_STATE_HOME", root.path())
        .env_remove("REGIA_FAKE_PROVIDER")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let socket = root.path().join("regia/regiad.sock");
    let stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
                break stream;
            }
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, value: Value) {
        writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
    }
    async fn next(reader: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>) -> Value {
        serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(10), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}});
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    send(&mut write, hello.clone()).await;
    next(&mut lines).await;
    send(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"codex","cwd":root.path()}})).await;
    let thread = next(&mut lines).await["result"]["thread"]["thread_id"].clone();
    assert!(thread.is_string(), "thread creation failed: {thread}");
    let command = regia_protocol::CommandId::new();
    let request = json!({"jsonrpc":"2.0","id":3,"method":"thread.send","params":{"command_id":command,"thread_id":thread,"text":"held"}});
    send(&mut write, request.clone()).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !root.path().join("waiting").exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    send(&mut write, json!({"jsonrpc":"2.0","id":4,"method":"daemon.status"})).await;
    drop(lines);
    drop(write);
    // Give the status response a chance to fail and tear down the connection.
    tokio::time::sleep(Duration::from_millis(100)).await;
    std::fs::write(root.path().join("release"), "").unwrap();
    let (read, mut write) = tokio::net::UnixStream::connect(&socket).await.unwrap().into_split();
    let mut lines = BufReader::new(read).lines();
    send(&mut write, hello).await;
    next(&mut lines).await;
    // A retry can observe the reservation while the original command is finishing.
    let response = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            send(&mut write, request.clone()).await;
            let response = next(&mut lines).await;
            if response.get("result").is_some() {
                break response;
            }
            assert_eq!(response["error"]["data"]["params"]["reason"], "command_outcome_unknown");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("accepted command never persisted its result");
    send(&mut write, request).await;
    assert_eq!(next(&mut lines).await["result"], response["result"]);
    send(&mut write, json!({"jsonrpc":"2.0","id":5,"method":"daemon.shutdown"})).await;
    next(&mut lines).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn sigterm_reaps_codex_process_group_during_initialize() {
    sigterm_reaps_initializing_provider("codex").await;
}

#[tokio::test]
async fn sigterm_reaps_claude_process_group_before_initial_response() {
    sigterm_reaps_initializing_provider("claude-code").await;
}

async fn sigterm_reaps_initializing_provider(provider: &str) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let program = root.path().join(if provider == "codex" { "codex" } else { "claude" });
    let pids_path = root.path().join("pids");
    let script = r##"#!/usr/bin/python3
import json,os,signal,subprocess,sys,time
for line in sys.stdin:
    data = json.loads(line)
    if os.environ['REGIA_TEST_KIND'] == 'codex' and data.get('method') != 'initialize': continue
    child = subprocess.Popen([sys.executable,'-c','import signal,time; signal.signal(signal.SIGTERM,signal.SIG_IGN); print("ready",flush=True); signal.pause()'],stdout=subprocess.PIPE,text=True)
    assert child.stdout.readline().strip() == 'ready'
    with open(os.environ['REGIA_TEST_PIDS'] + '.tmp', 'w') as f: f.write(str(os.getpid()) + ' ' + str(child.pid))
    os.replace(os.environ['REGIA_TEST_PIDS'] + '.tmp', os.environ['REGIA_TEST_PIDS'])
    while True: time.sleep(1)
"##;
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![root.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_regiad"))
        .arg("serve")
        .env("XDG_RUNTIME_DIR", root.path())
        .env("XDG_STATE_HOME", root.path())
        .env_remove("REGIA_FAKE_PROVIDER")
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("REGIA_TEST_KIND", provider)
        .env("REGIA_TEST_PIDS", &pids_path)
        .kill_on_drop(true)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let socket = root.path().join("regia/regiad.sock");
    let stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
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
    async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, value: Value) {
        writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
    }
    async fn next(reader: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>) -> Value {
        serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(10), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }
    send(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    next(&mut lines).await;
    send(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":provider,"cwd":root.path()}})).await;
    if provider == "claude-code" {
        let response = next(&mut lines).await;
        let thread = response["result"]["thread"]["thread_id"].clone();
        assert!(thread.is_string(), "{response}");
        send(&mut write, json!({"jsonrpc":"2.0","id":3,"method":"thread.send","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread,"text":"hold"}})).await;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while !pids_path.exists() {
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pids: Vec<i32> = std::fs::read_to_string(&pids_path)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    struct Cleanup(i32);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(pid) = rustix::process::Pid::from_raw(self.0) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
        }
    }
    let _cleanup = Cleanup(pids[0]);
    let pid = rustix::process::Pid::from_raw(i32::try_from(daemon.id().unwrap()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), daemon.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    for pid in pids {
        let path = std::path::PathBuf::from(format!("/proc/{pid}"));
        tokio::time::timeout(Duration::from_secs(3), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("process {pid} survived daemon shutdown"));
    }
}
