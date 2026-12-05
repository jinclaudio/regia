#[path = "../../regia-daemon/src/server.rs"]
mod server;

use regia_client::{Client, Transport};
use regia_core::Core;
use regia_protocol::{event::EventPayload, ids::CommandId, methods};
use regia_providers::fake::FakeAdapter;
use regia_storage::NewEvent;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{net::UnixListener, sync::watch, task::JoinHandle};
use tokio_util::task::TaskTracker;

async fn setup() -> (tempfile::TempDir, Arc<Core>, Client, JoinHandle<()>) {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let core = Arc::new(
        Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
            .await
            .unwrap(),
    );
    let path = dir.path().join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    let client = Client::new(Transport::Unix(path));
    let server = serve(listener, core.clone());
    (dir, core, client, server)
}
fn serve(listener: UnixListener, core: Arc<Core>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (shutdown, _) = watch::channel(false);
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let core = core.clone();
            let shutdown = shutdown.clone();
            connections.spawn(async move {
                let _ = server::connection_tracked(stream, core, shutdown, 0, TaskTracker::new()).await;
            });
        }
    })
}

#[tokio::test]
async fn subscription_recovers_after_server_restart() {
    let (dir, core, client, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let make = |text: &str| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: text.into() });
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    core.store().append(vec![make("one")]).await.unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 1);
    server.abort();
    let _ = server.await;
    core.store().append(vec![make("two"), make("three")]).await.unwrap();
    let path = dir.path().join("socket");
    std::fs::remove_file(&path).unwrap();
    let server = serve(UnixListener::bind(path).unwrap(), core.clone());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .host_seq,
        2
    );
    assert_eq!(stream.next().await.unwrap().host_seq, 3);
    core.store().append(vec![make("four")]).await.unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 4);
    server.abort();
}
#[tokio::test]
async fn stdio_transport_connects_to_daemon() {
    let (dir, _core, _, server) = setup().await;
    let bridge = r#"import os, select, socket, sys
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
    let client = Client::new(Transport::Stdio {
        program: "python3".into(),
        args: vec![
            "-u".into(),
            "-c".into(),
            bridge.into(),
            dir.path().join("socket").display().to_string(),
        ],
    });
    assert_eq!(client.hello().await.unwrap().protocol.major, 0);
    let status: Value = client.request(methods::DAEMON_STATUS, &json!({})).await.unwrap();
    assert!(status["host_id"].is_string());
    server.abort();
}

#[tokio::test]
async fn hello_concurrent_requests_and_command_replay() {
    let (dir, _core, client, server) = setup().await;
    assert_eq!(client.hello().await.unwrap().protocol.major, 0);
    let empty = json!({});
    let (a, b): (Result<Value, _>, Result<Value, _>) = tokio::join!(
        client.request(methods::THREAD_LIST, &empty),
        client.request(methods::DAEMON_STATUS, &empty)
    );
    assert!(a.unwrap()["threads"].is_array());
    assert!(b.unwrap()["host_id"].is_string());
    let id = CommandId::new();
    let params = json!({"provider":"fake","cwd":dir.path().to_str().unwrap()})
        .as_object()
        .unwrap()
        .clone();
    let (_, first): (_, Value) = client
        .command(methods::THREAD_CREATE, params.clone(), Some(id))
        .await
        .unwrap();
    let (_, second): (_, Value) = client.command(methods::THREAD_CREATE, params, Some(id)).await.unwrap();
    assert_eq!(first, second);
    let generated: Value = client
        .request(
            methods::THREAD_CREATE,
            &json!({"provider":"fake","cwd":dir.path().to_str().unwrap()}),
        )
        .await
        .unwrap();
    assert_ne!(first["thread"]["thread_id"], generated["thread"]["thread_id"]);
    server.abort();
}
#[tokio::test]
async fn subscription_replays_and_receives_live_events() {
    let (dir, core, client, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let make = |text: &str| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: text.into() });
    core.store().append(vec![make("one"), make("two")]).await.unwrap();
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 1);
    assert_eq!(stream.next().await.unwrap().host_seq, 2);
    core.store().append(vec![make("three")]).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .host_seq,
        3
    );
    server.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn real_broadcast_lagged_replays_every_event() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (dir, core, _client, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let proxy_path = dir.path().join("proxy");
    let listener = UnixListener::bind(&proxy_path).unwrap();
    let daemon_path = dir.path().join("socket");
    let (lag_tx, mut lag_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel();
    let proxy = tokio::spawn(async move {
        loop {
            let (incoming, _) = listener.accept().await.unwrap();
            let outgoing = tokio::net::UnixStream::connect(&daemon_path).await.unwrap();
            let lag_tx = lag_tx.clone();
            let ready_tx = ready_tx.clone();
            tokio::spawn(async move {
                let (mut client_read, mut client_write) = incoming.into_split();
                let (server_read, mut server_write) = outgoing.into_split();
                let forward = async {
                    let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                };
                let reverse = async {
                    let mut lines = BufReader::new(server_read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.contains("\"method\":\"lagged\"") {
                            let _ = lag_tx.send(());
                        }
                        if line.contains("\"replayed\"") && line.contains("\"subscription_id\"") {
                            let _ = ready_tx.send(());
                        }
                        if client_write.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                };
                tokio::select! { _ = forward => {}, _ = reverse => {} }
            });
        }
    });
    let client = Client::new(Transport::Unix(proxy_path));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), ready_rx.recv())
        .await
        .unwrap()
        .unwrap();
    // Freeze this current-thread runtime while a separate runtime commits one batch.
    // The daemon cannot poll its broadcast receiver until all 1100 events exist.
    let store = core.store().clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let events = (0..1100)
                .map(|_| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: "x".into() }))
                .collect();
            store.append(events).await.unwrap();
        });
    })
    .join()
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), lag_rx.recv())
        .await
        .unwrap()
        .unwrap();
    for expected in 1..=1100 {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.host_seq, expected);
    }
    proxy.abort();
    server.abort();
}

#[tokio::test]
async fn bounded_replay_makes_progress_for_slow_consumer() {
    let (dir, core, _, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let events = (0..600)
        .map(|_| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: "x".into() }))
        .collect();
    core.store().append(events).await.unwrap();
    let client = Client::new(Transport::Unix(dir.path().join("socket"))).with_subscription_limits(3, 4096);
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    for expected in 1..=600 {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let event = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.host_seq, expected);
        assert!(stream.buffered_usage().0 <= 3);
    }
    server.abort();
}

#[tokio::test]
async fn replay_five_thousand_events() {
    let (dir, core, _, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let events = (0..5000)
        .map(|_| NewEvent::new(thread.thread_id, None, 1, EventPayload::TextDelta { text: "x".into() }))
        .collect();
    core.store().append(events).await.unwrap();
    let client = Client::new(Transport::Unix(dir.path().join("socket")));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    for expected in 1..=5000 {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.host_seq, expected);
    }
    server.abort();
}

#[tokio::test]
async fn large_user_message_is_rejected() {
    let (_dir, _core, client, server) = setup().await;
    let params = json!({"thread_id":"00000000-0000-0000-0000-000000000001", "text":"x".repeat(33 * 1024 * 1024)});
    let result: Result<Value, _> = client.request(methods::THREAD_SEND, &params).await;
    match result {
        Err(regia_client::Error::Protocol(error)) => {
            assert_eq!(error.kind, regia_protocol::ErrorKind::InvalidParams);
            assert_eq!(error.params.get("reason"), Some(&json!("message_too_large")));
        }
        other => panic!("unexpected response: {other:?}"),
    }
    server.abort();
}

#[tokio::test]
async fn oversized_output_is_truncated_and_followed_by_next_event() {
    let (dir, core, client, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    core.store()
        .append(vec![
            NewEvent::new(
                thread.thread_id,
                None,
                1,
                EventPayload::TextDelta {
                    text: "x".repeat(10 * 1024 * 1024),
                },
            ),
            NewEvent::new(
                thread.thread_id,
                None,
                2,
                EventPayload::TextDelta { text: "next".into() },
            ),
        ])
        .await
        .unwrap();
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.host_seq, 1);
    assert_eq!(first.event.truncated, Some(true));
    assert!(first.event.original_bytes.unwrap() > 10 * 1024 * 1024);
    assert!(serde_json::to_vec(&first.event).unwrap().len() <= 4 * 1024 * 1024);
    assert_eq!(stream.next().await.unwrap().host_seq, 2);
    server.abort();
}

#[tokio::test]
async fn dropping_subscription_releases_receiver_and_allows_resubscribe() {
    let (_dir, core, client, server) = setup().await;
    let first = client.subscribe(Some(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while core.store().subscriber_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), async {
        while core.store().subscriber_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let second = client.subscribe(Some(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while core.store().subscriber_count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(second);
    tokio::time::timeout(Duration::from_secs(5), async {
        while core.store().subscriber_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn provider_large_output_does_not_block_following_event() {
    use regia_providers::fake::FakePlan;
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let fake = FakeAdapter::new().with_plan(FakePlan::chunks(["x".repeat(10 * 1024 * 1024), "next".into()]));
    let core = Arc::new(Core::open(dir.path().join("db"), vec![Arc::new(fake)]).await.unwrap());
    let listener = UnixListener::bind(dir.path().join("socket")).unwrap();
    let server = serve(listener, core.clone());
    let client = Client::new(Transport::Unix(dir.path().join("socket")));
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    core.send(thread.thread_id, "hello".into()).await.unwrap();
    let mut truncated = false;
    let mut next = false;
    let mut kinds = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event = stream.next().await.unwrap();
            kinds.push(format!("{} {:?}", event.event.payload.kind(), event.event.truncated));
            if event.event.truncated == Some(true) {
                truncated = true;
            }
            if matches!(&event.event.payload, EventPayload::TextDelta { text } if text == "next") {
                next = true;
            }
            if matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(truncated && next, "events: {kinds:?}");
    server.abort();
}

#[tokio::test]
async fn oversized_native_event_omits_raw_but_keeps_type() {
    let (dir, core, client, server) = setup().await;
    let thread = core
        .create_thread("fake", dir.path().to_path_buf(), None)
        .await
        .unwrap();
    core.store()
        .append(vec![NewEvent::new(
            thread.thread_id,
            None,
            1,
            EventPayload::NativeEvent {
                provider: "fake".into(),
                raw: json!({"type":"huge", "data":"x".repeat(5 * 1024 * 1024)}),
            },
        )])
        .await
        .unwrap();
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .unwrap()
        .unwrap();
    let value = serde_json::to_value(&event.event).unwrap();
    assert_eq!(value["native_type"], "huge");
    assert!(value.get("raw").is_none());
    assert_eq!(value["truncated"], true);
    server.abort();
}

#[tokio::test]
async fn workspaces_are_reused_and_cannot_delete_thread_history() {
    let (dir, core, client, server) = setup().await;
    let path = dir.path().to_str().unwrap();
    let first: methods::WorkspaceInfo = client
        .request(methods::WORKSPACE_CREATE, &json!({"path":path}))
        .await
        .unwrap();
    let again: methods::WorkspaceInfo = client
        .request(methods::WORKSPACE_CREATE, &json!({"path":path}))
        .await
        .unwrap();
    assert_eq!(first.workspace_id, again.workspace_id);
    let result: methods::WorkspaceListResult = client.request(methods::WORKSPACE_LIST, &json!({})).await.unwrap();
    assert_eq!(result.workspaces.len(), 1);
    let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
    let result: Value = client
        .request(methods::WORKSPACE_REMOVE, &json!({"workspace_id":first.workspace_id}))
        .await
        .unwrap();
    assert_eq!(result["removed"], false);
    assert!(
        core.readers()
            .execute(move |conn| Ok(regia_storage::ReadStore::new(conn).thread(thread.thread_id)?))
            .await
            .unwrap()
            .is_some()
    );
    let result: Value = client
        .request(
            methods::WORKSPACE_RENAME,
            &json!({"workspace_id":first.workspace_id,"name":"Renamed"}),
        )
        .await
        .unwrap();
    assert_eq!(result["updated"], true);
    let result: methods::WorkspaceListResult = client.request(methods::WORKSPACE_LIST, &json!({})).await.unwrap();
    assert_eq!(result.workspaces[0].name, "Renamed");
    assert!(
        client
            .request::<_, Value>(methods::WORKSPACE_CREATE, &json!({"path":"relative"}))
            .await
            .is_err()
    );
    server.abort();
}
