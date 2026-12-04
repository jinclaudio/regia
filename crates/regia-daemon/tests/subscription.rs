#[path = "../src/server.rs"]
mod server;

use regia_core::Core;
use regia_protocol::event::EventPayload;
use regia_providers::fake::FakeAdapter;
use regia_storage::NewEvent;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

async fn connection(
    stream: UnixStream,
    core: Arc<Core>,
    shutdown: watch::Sender<bool>,
    started_ms: i64,
) -> anyhow::Result<()> {
    server::connection_tracked(stream, core, shutdown, started_ms, tokio_util::task::TaskTracker::new()).await
}

async fn request(writer: &mut tokio::net::unix::OwnedWriteHalf, value: Value) {
    writer.write_all(format!("{value}\n").as_bytes()).await.unwrap();
}

async fn recv(reader: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>) -> Value {
    loop {
        let line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["method"] != "replay_complete" {
            return value;
        }
    }
}

async fn setup() -> (tempfile::TempDir, Arc<Core>) {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
        .await
        .unwrap();
    (dir, Arc::new(core))
}

#[tokio::test]
async fn handshake_required_and_incompatible_closes_connection() {
    // Scenarios: 未握手即调用, 版本不兼容.
    let (_dir, core) = setup().await;
    let (client, server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let task = tokio::spawn(connection(server, core, tx, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"thread.list"})).await;
    assert_eq!(recv(&mut lines).await["error"]["data"]["kind"], "handshake_required");
    request(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"hello","params":{"protocol":{"major":42,"minor":0},"client_name":"test","client_version":"1"}})).await;
    assert_eq!(recv(&mut lines).await["error"]["data"]["kind"], "protocol_incompatible");
    assert!(lines.next_line().await.unwrap().is_none());
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn concurrent_requests_preserve_ids_and_missing_resource() {
    // Scenarios: 并发请求, 资源不存在.
    let (_dir, core) = setup().await;
    let (client, server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let task = tokio::spawn(connection(server, core, tx, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    let missing = regia_protocol::ThreadId::new();
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"thread.get","params":{"thread_id": missing}}),
    )
    .await;
    request(&mut write, json!({"jsonrpc":"2.0","id":3,"method":"thread.list"})).await;
    let a = recv(&mut lines).await;
    let b = recv(&mut lines).await;
    let (missing_response, list_response) = if a["id"] == 2 { (a, b) } else { (b, a) };
    assert_eq!(list_response["id"], 3);
    assert_eq!(missing_response["error"]["data"]["kind"], "not_found");
    assert_eq!(missing_response["error"]["data"]["params"]["resource"], "thread");
    assert_eq!(missing_response["error"]["data"]["params"]["id"], missing.to_string());
    drop(write);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn reconnect_replays_then_receives_live_events() {
    // Scenario: 断线重连.
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let make = |text: &str| {
        NewEvent::new(
            thread.thread_id,
            None,
            1,
            EventPayload::TextDelta { text: text.to_owned() },
        )
    };
    core.store().append(vec![make("one"), make("two")]).await.unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let task = tokio::spawn(connection(server, core.clone(), tx, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    assert!(recv(&mut lines).await.get("result").is_some());
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"after_host_seq":1}}),
    )
    .await;
    assert_eq!(recv(&mut lines).await["result"]["after_host_seq"], 2);
    assert_eq!(recv(&mut lines).await["params"]["host_seq"], 2);
    core.store().append(vec![make("three")]).await.unwrap();
    assert_eq!(recv(&mut lines).await["params"]["host_seq"], 3);
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}
#[tokio::test]
async fn slow_subscriber_lags_without_blocking_fast_subscriber() {
    // Scenario: 客户端停止读取.
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let (slow, slow_server) = UnixStream::pair().unwrap();
    let (fast, fast_server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let slow_task = tokio::spawn(connection(slow_server, core.clone(), tx.clone(), 0));
    let fast_task = tokio::spawn(connection(fast_server, core.clone(), tx, 0));
    let (slow_read, mut slow_write) = slow.into_split();
    let (fast_read, mut fast_write) = fast.into_split();
    let mut slow_lines = BufReader::new(slow_read).lines();
    let mut fast_lines = BufReader::new(fast_read).lines();
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}});
    request(&mut slow_write, hello.clone()).await;
    request(&mut fast_write, hello).await;
    recv(&mut slow_lines).await;
    recv(&mut fast_lines).await;
    let subscribe = json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{}});
    request(&mut slow_write, subscribe.clone()).await;
    request(&mut fast_write, subscribe).await;
    recv(&mut slow_lines).await;
    recv(&mut fast_lines).await;
    let text = "x".repeat(4096);
    for batch in 0..120 {
        let events = (0..10)
            .map(|_| {
                NewEvent::new(
                    thread.thread_id,
                    None,
                    1,
                    EventPayload::TextDelta { text: text.clone() },
                )
            })
            .collect();
        core.store().append(events).await.unwrap();
        for i in 0..10 {
            assert_eq!(recv(&mut fast_lines).await["params"]["host_seq"], batch * 10 + i + 1);
        }
    }
    let mut saw_lagged = false;
    while let Ok(Ok(Some(line))) = tokio::time::timeout(Duration::from_secs(5), slow_lines.next_line()).await {
        let message: Value = serde_json::from_str(&line).unwrap();
        if message["method"] == "lagged" {
            saw_lagged = true;
            break;
        }
    }
    assert!(saw_lagged, "slow subscriber must receive lagged");
    drop(slow_write);
    drop(fast_write);
    slow_task.await.unwrap().unwrap();
    fast_task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn future_cursor_filters_new_events_until_cursor_is_passed() {
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core.clone(), shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"after_host_seq":2}}),
    )
    .await;
    assert_eq!(recv(&mut lines).await["result"]["after_host_seq"], 2);
    let events = (0..3)
        .map(|_| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: "x".into() }))
        .collect();
    core.store().append(events).await.unwrap();
    assert_eq!(recv(&mut lines).await["params"]["host_seq"], 3);
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn unavailable_provider_and_missing_workspace_return_structured_errors() {
    // Scenario: Provider 未安装.
    let (dir, core) = setup().await;
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core, shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"missing","cwd":dir.path()}})).await;
    let response = recv(&mut lines).await;
    assert_eq!(response["error"]["data"]["kind"], "provider_unavailable");
    assert_eq!(response["error"]["data"]["params"]["provider"], "missing");
    let missing_path = dir.path().join("absent");
    request(&mut write, json!({"jsonrpc":"2.0","id":3,"method":"thread.create","params":{"command_id":regia_protocol::CommandId::new(),"provider":"fake","cwd":missing_path}})).await;
    assert_eq!(recv(&mut lines).await["error"]["data"]["kind"], "workspace_not_found");
    drop(write);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn three_fake_sessions_run_without_cross_talk() {
    // Scenario: 三个会话同时运行（fake providers；真实 Provider 仍需验收）。
    use regia_protocol::event::PermissionDecision;
    use regia_providers::fake::{FakeConfig, FakePlan};
    use std::collections::HashMap;
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let config = FakeConfig {
        plans: vec![FakePlan::permission("shell", json!({}))],
        ..Default::default()
    };
    let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::with_config(config))])
        .await
        .unwrap();
    let mut events = core.subscribe();
    let mut turns = HashMap::new();
    for _ in 0..3 {
        let thread = core
            .create_thread("fake", dir.path().to_path_buf(), None)
            .await
            .unwrap();
        let turn = core.send(thread.thread_id, "hello".into()).await.unwrap();
        turns.insert(thread.thread_id, turn);
    }
    let mut pending = Vec::new();
    while pending.len() < 3 {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        if event.turn_id.is_some() {
            assert_eq!(event.turn_id, turns.get(&event.thread_id).copied());
        }
        if let EventPayload::PermissionRequest { request_id, .. } = event.event.payload {
            pending.push((event.thread_id, request_id));
        }
    }
    for (thread, request) in pending {
        core.respond_permission(thread, request, PermissionDecision::Allow)
            .await
            .unwrap();
    }
    let mut completed = std::collections::HashSet::new();
    while completed.len() < 3 {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        if event.turn_id.is_some() {
            assert_eq!(event.turn_id, turns.get(&event.thread_id).copied());
        }
        if matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
            completed.insert(event.thread_id);
        }
    }
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn disconnected_client_can_replay_events_produced_while_away() {
    // Scenarios: 关闭桌面窗口, 断线重连.
    use regia_protocol::event::PermissionDecision;
    use regia_providers::fake::{FakeConfig, FakePlan};
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let config = FakeConfig {
        plans: vec![FakePlan::permission("shell", json!({}))],
        ..Default::default()
    };
    let core = Arc::new(
        Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::with_config(config))])
            .await
            .unwrap(),
    );
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let mut observer = core.subscribe();
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core.clone(), shutdown.clone(), 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{}}),
    )
    .await;
    recv(&mut lines).await;
    core.send(thread.thread_id, "hello".into()).await.unwrap();
    let (seq, permission) = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), observer.recv())
            .await
            .unwrap()
            .unwrap();
        if let EventPayload::PermissionRequest { request_id, .. } = event.event.payload {
            break (event.host_seq, request_id);
        }
    };
    drop(write);
    drop(lines);
    let _ = task.await.unwrap();
    core.respond_permission(thread.thread_id, permission, PermissionDecision::Allow)
        .await
        .unwrap();
    let last = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), observer.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
            break event.host_seq;
        }
    };
    let (client, peer) = UnixStream::pair().unwrap();
    let task = tokio::spawn(connection(peer, core.clone(), shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":3,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":4,"method":"events.subscribe","params":{"after_host_seq":seq}}),
    )
    .await;
    let mut seen = Vec::new();
    assert_eq!(recv(&mut lines).await["id"], 4);
    loop {
        let value = recv(&mut lines).await;
        seen.push(value["params"]["host_seq"].as_u64().unwrap());
        if seen.last() == Some(&last) {
            break;
        }
    }
    assert_eq!(seen.last(), Some(&last));
    assert!(seen.windows(2).all(|pair| pair[0] < pair[1]));
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn uncertain_command_retry_returns_structured_error_without_execution() {
    // Scenario: 网络重试（崩溃结果未知，保守拒绝重试）.
    let (dir, core) = setup().await;
    let command = regia_protocol::CommandId::new();
    let id = command.to_string();
    core.store()
        .execute(move |store| store.reserve_command(&id, "thread.create", 1))
        .await
        .unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core.clone(), shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.create","params":{"command_id":command,"provider":"fake","cwd":dir.path()}})).await;
    let result = recv(&mut lines).await;
    assert_eq!(result["error"]["data"]["kind"], "internal");
    assert_eq!(result["error"]["data"]["params"]["reason"], "command_outcome_unknown");
    assert_eq!(result["error"]["data"]["params"]["command_id"], command.to_string());
    assert!(core.store().execute(|store| store.threads()).await.unwrap().is_empty());
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn blocked_socket_times_out_and_client_can_reconnect() {
    // Scenario: 慢客户端写入超时.
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let (slow, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core.clone(), shutdown.clone(), 0));
    let (read, mut write) = slow.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{}}),
    )
    .await;
    recv(&mut lines).await;
    core.store()
        .append(vec![NewEvent::new(
            thread.thread_id,
            None,
            1,
            EventPayload::TextDelta {
                text: "x".repeat(4 * 1024 * 1024),
            },
        )])
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(8), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    drop(write);
    drop(lines);
    let (client, peer) = UnixStream::pair().unwrap();
    let task = tokio::spawn(connection(peer, core.clone(), shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":3,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":4,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    assert_eq!(recv(&mut lines).await["id"], 4);
    assert_eq!(recv(&mut lines).await["params"]["host_seq"], 1);
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn socket_half_close_drains_both_responses() {
    // Scenario: 并发请求后立即 EOF.
    let (_dir, core) = setup().await;
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core, shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"protocol\":{\"major\":0,\"minor\":1},\"client_name\":\"test\",\"client_version\":\"1\"}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"daemon.status\"}\n").await.unwrap();
    write.shutdown().await.unwrap();
    let a = recv(&mut lines).await;
    let b = recv(&mut lines).await;
    assert_eq!(a["id"], 1);
    assert_eq!(b["id"], 2);
    assert!(a.get("result").is_some() && b.get("result").is_some());
    assert!(lines.next_line().await.unwrap().is_none());
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn replay_overlaps_live_writes_without_gaps_or_duplicates() {
    // Scenario: 补发期间并发写入。
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let events = (0..300)
        .map(|_| {
            NewEvent::new(
                thread.thread_id,
                None,
                1,
                EventPayload::TextDelta { text: "x".repeat(4096) },
            )
        })
        .collect();
    core.store().append(events).await.unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core.clone(), shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    assert_eq!(recv(&mut lines).await["id"], 2);
    assert_eq!(recv(&mut lines).await["params"]["host_seq"], 1);
    core.store()
        .append(vec![NewEvent::new(
            thread.thread_id,
            None,
            2,
            EventPayload::TextDelta { text: "live".into() },
        )])
        .await
        .unwrap();
    let mut seqs = vec![1];
    while seqs.len() < 301 {
        let event = recv(&mut lines).await;
        if let Some(seq) = event["params"]["host_seq"].as_u64() {
            seqs.push(seq);
        }
    }
    assert_eq!(seqs, (1..=301).collect::<Vec<_>>());
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn read_requests_do_not_wait_for_busy_writer() {
    // Scenario: 写线程繁忙时只读请求仍可完成。
    let (_dir, core) = setup().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer = core.store().clone();
    let blocked = tokio::spawn(async move {
        writer
            .execute(move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                Ok(())
            })
            .await
    });
    entered_rx.await.unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let (shutdown, _) = watch::channel(false);
    let task = tokio::spawn(connection(peer, core.clone(), shutdown, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(&mut write, json!({"jsonrpc":"2.0","id":2,"method":"thread.list"})).await;
    assert_eq!(recv(&mut lines).await["id"], 2);
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":3,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    assert_eq!(recv(&mut lines).await["id"], 3);
    release_tx.send(()).unwrap();
    blocked.await.unwrap().unwrap();
    drop(write);
    task.await.unwrap().unwrap();
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn replay_batches_allow_status_during_history() {
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let batch = (0..5000)
        .map(|_| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: "x".into() }))
        .collect();
    core.store().append(batch).await.unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let task = tokio::spawn(connection(server, core, tx, 0));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    request(&mut write, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    assert_eq!(recv(&mut lines).await["id"], 2);
    let first = recv(&mut lines).await;
    assert_eq!(first["method"], "event");
    request(&mut write, json!({"jsonrpc":"2.0","id":3,"method":"daemon.status"})).await;
    let mut events = 1;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = recv(&mut lines).await;
            if message["id"] == 3 {
                assert_eq!(message["result"]["last_host_seq"], 5000);
                break;
            }
            assert_ne!(message["id"], 2, "replay completed before status");
            if message["method"] == "event" {
                events += 1;
            }
        }
    })
    .await
    .unwrap();
    assert!(events < 5000);
    task.abort();
}

#[tokio::test]
async fn permission_respond_rejects_mismatched_thread_before_decision() {
    use regia_providers::fake::FakePlan;
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let core = Arc::new(
        Core::open(
            dir.path().join("db"),
            vec![Arc::new(
                FakeAdapter::new().with_plan(FakePlan::permission("shell", json!({}))),
            )],
        )
        .await
        .unwrap(),
    );
    let mut events = core.subscribe();
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let other = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    core.send(thread.thread_id, "request".into()).await.unwrap();
    let permission = loop {
        if let EventPayload::PermissionRequest { request_id, .. } = events.recv().await.unwrap().event.payload {
            break request_id;
        }
    };
    let (client, server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let task = tokio::spawn(connection(server, core, tx, 0));
    let (reader, mut writer) = client.into_split();
    let mut lines = BufReader::new(reader).lines();
    request(&mut writer, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    recv(&mut lines).await;
    request(&mut writer, json!({"jsonrpc":"2.0","id":2,"method":"permission.respond","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":other.thread_id,"request_id":permission,"decision":"deny"}})).await;
    assert_eq!(recv(&mut lines).await["error"]["data"]["kind"], "not_found");
    request(&mut writer, json!({"jsonrpc":"2.0","id":3,"method":"permission.respond","params":{"command_id":regia_protocol::CommandId::new(),"thread_id":thread.thread_id,"request_id":permission,"decision":"allow"}})).await;
    assert_eq!(recv(&mut lines).await["result"]["decision"], "allow");
    drop(writer);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn half_close_drains_accepted_subscription_replay() {
    let (dir, core) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    core.store()
        .append(vec![NewEvent::new(
            thread.thread_id,
            None,
            1,
            EventPayload::TextDelta { text: "x".into() },
        )])
        .await
        .unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let (tx, _) = watch::channel(false);
    let task = tokio::spawn(connection(server, core, tx, 0));
    let (reader, mut writer) = client.into_split();
    let mut lines = BufReader::new(reader).lines();
    request(&mut writer, json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":{"major":0,"minor":1},"client_name":"test","client_version":"1"}})).await;
    request(
        &mut writer,
        json!({"jsonrpc":"2.0","id":2,"method":"events.subscribe","params":{"after_host_seq":0}}),
    )
    .await;
    writer.shutdown().await.unwrap();
    assert_eq!(recv(&mut lines).await["id"], 1);
    assert_eq!(recv(&mut lines).await["id"], 2);
    assert_eq!(recv(&mut lines).await["params"]["host_seq"], 1);
    task.await.unwrap().unwrap();
}
