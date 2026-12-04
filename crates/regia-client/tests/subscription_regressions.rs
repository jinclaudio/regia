use regia_client::{Client, Error, Transport};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        UnixListener,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};
type LinesIn = Lines<BufReader<OwnedReadHalf>>;
async fn read(lines: &mut LinesIn) -> Value {
    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
}
async fn send(w: &mut OwnedWriteHalf, v: Value) {
    w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
}
async fn handshake(listener: &UnixListener) -> (LinesIn, OwnedWriteHalf) {
    let (s, _) = listener.accept().await.unwrap();
    let (r, mut w) = s.into_split();
    let mut lines = BufReader::new(r).lines();
    let h = read(&mut lines).await;
    send(&mut w,json!({"jsonrpc":"2.0","id":h["id"],"result":{"protocol":{"major":0,"minor":2},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}})).await;
    (lines, w)
}
fn event(seq: u64, generation: u64) -> Value {
    json!({"jsonrpc":"2.0","method":"event","params":{"subscription_id":generation,"host_seq":seq,"thread_id":"00000000-0000-0000-0000-000000000002","thread_seq":seq,"ts_ms":0,"event":{"type":"text_delta","text":"x"}}})
}
fn ack(req: &Value, high: u64, generation: u64) -> Value {
    json!({"jsonrpc":"2.0","id":req["id"],"result":{"after_host_seq":high,"replayed":0,"subscription_id":generation}})
}
fn status(req: &Value, high: u64) -> Value {
    json!({"jsonrpc":"2.0","id":req["id"],"result":{"host_id":"00000000-0000-0000-0000-000000000001","daemon_version":"test","pid":1,"started_ms":0,"last_host_seq":high,"running_threads":0}})
}
#[tokio::test]
async fn health_waits_for_subscription_acknowledgement() {
    use regia_client::ConnectionHealth;
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (release, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let request = read(&mut lines).await;
        wait.await.unwrap();
        send(&mut writer, ack(&request, 0, 1)).await;
        let _ = lines.next_line().await;
    });
    let client = Client::new(Transport::Unix(path));
    let mut health = client.health();
    let stream = client.subscribe(Some(0)).await.unwrap();
    assert!(!matches!(*health.borrow(), ConnectionHealth::Subscribed(_)));
    release.send(()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        health.wait_for(|h| matches!(h, ConnectionHealth::Subscribed(_))),
    )
    .await
    .unwrap()
    .unwrap();
    drop(stream);
    server.await.unwrap();
}

#[tokio::test]
async fn health_generation_changes_after_fast_reconnect() {
    use regia_client::ConnectionHealth;
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (release, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, mut writer) = handshake(&listener).await;
        let request = read(&mut first).await;
        send(&mut writer, ack(&request, 0, 1)).await;
        wait.await.unwrap();
        drop(first);
        drop(writer);
        let (mut second, mut writer) = handshake(&listener).await;
        let request = read(&mut second).await;
        send(&mut writer, ack(&request, 0, 1)).await;
        let _ = second.next_line().await;
    });
    let client = Client::new(Transport::Unix(path));
    let mut health = client.health();
    let stream = client.subscribe(Some(0)).await.unwrap();
    let first = *tokio::time::timeout(
        Duration::from_secs(2),
        health.wait_for(|h| matches!(h, ConnectionHealth::Subscribed(_))),
    )
    .await
    .unwrap()
    .unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        health.wait_for(|h| matches!(h, ConnectionHealth::Subscribed(_)) && *h != first),
    )
    .await
    .unwrap()
    .unwrap();
    drop(stream);
    server.await.unwrap();
}

#[tokio::test]
async fn unresponsive_rpc_times_out_and_next_request_reconnects() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (written, written_wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, _writer) = handshake(&listener).await;
        let request = read(&mut first).await;
        assert_eq!(request["method"], "daemon.status");
        written.send(()).unwrap();
        assert!(first.next_line().await.unwrap().is_none());
        let (mut second, mut writer) = handshake(&listener).await;
        let request = read(&mut second).await;
        send(&mut writer, status(&request, 8)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .request::<_, regia_protocol::methods::DaemonStatus>("daemon.status", &json!({}))
            .await
    });
    written_wait.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(matches!(first.await.unwrap(), Err(Error::Disconnected(_))));
    let result: regia_protocol::methods::DaemonStatus = client.request("daemon.status", &json!({})).await.unwrap();
    assert_eq!(result.last_host_seq, 8);
    server.await.unwrap();
}

#[tokio::test]
async fn lost_first_confirmation_reconnects_from_known_baseline() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut r, mut w) = handshake(&listener).await;
        let req = read(&mut r).await;
        assert_eq!(req["method"], "daemon.status");
        send(&mut w, status(&req, 5)).await;
        let sub = read(&mut r).await;
        assert_eq!(sub["params"]["after_host_seq"], 5);
        drop(w);
        drop(r);
        let (mut r, mut w) = handshake(&listener).await;
        let sub = read(&mut r).await;
        assert_eq!(sub["params"]["after_host_seq"], 5);
        send(&mut w, event(6, 1)).await;
        send(&mut w, ack(&sub, 6, 1)).await;
        send(&mut w, event(7, 1)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let mut stream = tokio::time::timeout(Duration::from_secs(5), client.subscribe(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 6);
    assert_eq!(stream.next().await.unwrap().host_seq, 7);
    server.await.unwrap();
}
#[tokio::test]
async fn replacement_discards_old_generation_notifications() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut r, mut w) = handshake(&listener).await;
        let first = read(&mut r).await;
        let old = 1;
        send(&mut w, ack(&first, 0, old)).await;
        let second = read(&mut r).await;
        let new = 2;
        assert_ne!(old, new);
        send(&mut w, event(100, old)).await;
        send(&mut w, event(1, new)).await;
        send(&mut w, ack(&second, 1, new)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let first = client.subscribe(Some(0)).await.unwrap();
    drop(first);
    let mut second = client.subscribe(Some(0)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), second.next())
            .await
            .unwrap()
            .unwrap()
            .host_seq,
        1
    );
    server.await.unwrap();
}
#[tokio::test]
async fn oversized_cursor_uses_confirmed_live_baseline() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut r, mut w) = handshake(&listener).await;
        let req = read(&mut r).await;
        send(&mut w, status(&req, 10)).await;
        let sub = read(&mut r).await;
        assert_eq!(sub["params"]["after_host_seq"], 10);
        send(&mut w, ack(&sub, 10, 1)).await;
        send(&mut w, event(11, 1)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let mut stream = client.subscribe(Some(i64::MAX as u64 + 1)).await.unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 11);
    server.await.unwrap();
}
#[tokio::test]
async fn silent_hello_times_out_and_drop_closes_transport() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (r, _w) = socket.into_split();
        let mut lines = BufReader::new(r).lines();
        let _ = read(&mut lines).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    });
    let client = Client::new(Transport::Unix(path)).with_handshake_timeout(Duration::from_millis(50));
    assert!(matches!(client.hello().await, Err(Error::Disconnected(_))));
    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn stalled_reconnect_rejects_pending_rpc_and_cancels_on_drop() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (observed, reached) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        send(&mut writer, ack(&sub, 0, 1)).await;
        drop(lines);
        drop(writer);
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, _writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        let _ = read(&mut lines).await;
        let _ = observed.send(());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    });
    let client = Client::new(Transport::Unix(path)).with_handshake_timeout(Duration::from_millis(100));
    let stream = client.subscribe(Some(0)).await.unwrap();
    reached.await.unwrap();
    let result: Result<Value, _> =
        tokio::time::timeout(Duration::from_secs(1), client.request("daemon.status", &json!({})))
            .await
            .unwrap();
    assert!(matches!(result, Err(Error::Disconnected(_))));
    drop(stream);
    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn replay_interrupted_before_ack_makes_delivery_progress() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let first = read(&mut lines).await;
        send(&mut writer, ack(&first, 0, 1)).await;
        drop(lines);
        drop(writer);
        let (mut lines, mut writer) = handshake(&listener).await;
        let _second = read(&mut lines).await;
        send(&mut writer, event(1, 1)).await;
        wait_release.await.unwrap();
        drop(lines);
        drop(writer);
        let (mut lines, mut writer) = handshake(&listener).await;
        let third = read(&mut lines).await;
        assert_eq!(third["params"]["after_host_seq"], 1);
        send(&mut writer, event(2, 1)).await;
        send(&mut writer, ack(&third, 2, 1)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .host_seq,
        1
    );
    let _ = release.send(());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .host_seq,
        2
    );
    server.await.unwrap();
}

#[tokio::test]
async fn dropping_last_client_cancels_stalled_hello() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (observed, reached) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, _writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        let _ = read(&mut lines).await;
        let _ = observed.send(());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    });
    let client = Client::new(Transport::Unix(path)).with_handshake_timeout(Duration::from_secs(30));
    let other = client.clone();
    let task = tokio::spawn(async move { other.hello().await });
    reached.await.unwrap();
    task.abort();
    let _ = task.await;
    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn old_minor_daemon_is_rejected_at_hello() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read_half, mut writer) = socket.into_split();
        let mut lines = BufReader::new(read_half).lines();
        let request = read(&mut lines).await;
        send(&mut writer, json!({"jsonrpc":"2.0","id":request["id"],"result":{"protocol":{"major":0,"minor":1},"daemon_version":"old","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}})).await;
    });
    let client = Client::new(Transport::Unix(path));
    assert!(matches!(client.hello().await, Err(Error::Incompatible { daemon, .. }) if daemon.minor == 1));
    server.await.unwrap();
}

#[tokio::test]
async fn slow_consumer_overflow_is_bounded_and_replays_in_order() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let (permit_tx, mut permit_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        send(&mut writer, ack(&sub, 0, 1)).await;
        for seq in 1..=8 {
            send(&mut writer, event(seq, 1)).await;
        }
        assert!(lines.next_line().await.unwrap().is_none());
        let _ = closed_tx.send(());
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        assert_eq!(sub["params"]["after_host_seq"], 3);
        for seq in 4..=8 {
            send(&mut writer, event(seq, 1)).await;
            permit_rx.recv().await.unwrap();
        }
        send(&mut writer, ack(&sub, 8, 1)).await;
    });
    let client = Client::new(Transport::Unix(path)).with_subscription_limits(3, 1024);
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), closed_rx)
        .await
        .unwrap()
        .unwrap();
    let (items, bytes) = stream.buffered_usage();
    assert!(items <= 3 && bytes <= 1024);
    for expected in 1..=8 {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .host_seq,
            expected
        );
        assert!(stream.buffered_usage().1 <= 1024);
        if expected >= 4 {
            permit_tx.send(()).unwrap();
        }
    }
    server.await.unwrap();
}

#[tokio::test]
async fn missing_subscribe_ack_times_out_even_with_events_and_status() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let _sub = read(&mut lines).await;
        send(&mut writer, event(1, 1)).await;
        let status_request = read(&mut lines).await;
        assert_eq!(status_request["method"], "daemon.status");
        send(&mut writer, status(&status_request, 1)).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        assert_eq!(sub["params"]["after_host_seq"], 1);
        send(&mut writer, ack(&sub, 1, 1)).await;
        send(&mut writer, event(2, 1)).await;
    });
    let client = Client::new(Transport::Unix(path)).with_subscribe_timeout(Duration::from_millis(100));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 1);
    let _: Value = client.request("daemon.status", &json!({})).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .host_seq,
        2
    );
    server.await.unwrap();
}

#[tokio::test]
async fn oversized_event_is_replaced_and_next_event_delivered() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        send(&mut writer, ack(&sub, 0, 1)).await;
        let mut oversized = event(1, 1);
        oversized["params"]["event"]["text"] = json!("x".repeat(10_000));
        send(&mut writer, oversized).await;
        send(&mut writer, event(2, 1)).await;
    });
    let client = Client::new(Transport::Unix(path)).with_subscription_limits(10, 1024);
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.host_seq, 1);
    assert!(
        matches!(first.event.payload, regia_protocol::event::EventPayload::Error { ref code, .. } if code == "event_too_large")
    );
    assert!(first.event.original_bytes.unwrap() > 10_000);
    assert_eq!(stream.next().await.unwrap().host_seq, 2);
    server.await.unwrap();
}

#[tokio::test]
async fn replay_progress_refreshes_idle_timeout() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        send(&mut writer, ack(&sub, 12, 1)).await;
        for seq in 1..=12 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            send(&mut writer, event(seq, 1)).await;
        }
    });
    let client = Client::new(Transport::Unix(path)).with_subscribe_timeout(Duration::from_millis(100));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    for seq in 1..=12 {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), stream.next())
                .await
                .unwrap()
                .unwrap()
                .host_seq,
            seq
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn cancelled_subscribe_before_handshake_does_not_send_request() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (observed, reached) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, _writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        let hello = read(&mut lines).await;
        assert_eq!(hello["method"], "hello");
        observed.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        let (mut lines, mut writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        assert_eq!(sub["method"], "events.subscribe");
        send(&mut writer, ack(&sub, 0, 1)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let copy = client.clone();
    let task = tokio::spawn(async move { copy.subscribe(Some(0)).await });
    reached.await.unwrap();
    task.abort();
    let _ = task.await;
    let _stream = tokio::time::timeout(Duration::from_secs(5), client.subscribe(Some(0)))
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn dropping_before_ack_unsubscribes_written_request() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (observed, reached) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut lines, _writer) = handshake(&listener).await;
        let sub = read(&mut lines).await;
        assert_eq!(sub["method"], "events.subscribe");
        observed.send(()).unwrap();
        let stop = tokio::time::timeout(Duration::from_secs(3), read(&mut lines))
            .await
            .unwrap();
        assert_eq!(stop["method"], "events.unsubscribe");
        assert_eq!(stop["params"]["subscription_id"], 1);
    });
    let client = Client::new(Transport::Unix(path));
    let stream = client.subscribe(Some(0)).await.unwrap();
    reached.await.unwrap();
    drop(stream);
    server.await.unwrap();
}

#[tokio::test]
async fn old_replay_complete_cannot_cancel_new_ack_timeout() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (ready, received) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let first = read(&mut lines).await;
        send(&mut writer, ack(&first, 0, 1)).await;
        send(&mut writer, event(1, 1)).await;
        let stop = read(&mut lines).await;
        assert_eq!(stop["method"], "events.unsubscribe");
        let second = read(&mut lines).await;
        assert_eq!(second["method"], "events.subscribe");
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","method":"replay_complete","params":{"subscription_id":1,"after_host_seq":1}}),
        )
        .await;
        ready.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    });
    let client = Client::new(Transport::Unix(path)).with_subscribe_timeout(Duration::from_millis(100));
    let mut first = client.subscribe(Some(0)).await.unwrap();
    assert_eq!(first.next().await.unwrap().host_seq, 1);
    drop(first);
    let _second = client.subscribe(Some(1)).await.unwrap();
    received.await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn old_daemon_never_receives_targeted_cancel() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut lines, mut writer) = handshake(&listener).await;
        let request = read(&mut lines).await;
        assert_eq!(request["method"], "daemon.status");
        send(&mut writer, status(&request, 8)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let result: Result<Value, Error> = client
        .request(
            "turn.cancel",
            &json!({
                "command_id":"00000000-0000-0000-0000-000000000003",
                "thread_id":"00000000-0000-0000-0000-000000000002",
                "expected_turn_id":"00000000-0000-0000-0000-000000000004"
            }),
        )
        .await;
    assert!(matches!(result, Err(Error::Protocol(error)) if error.kind == regia_protocol::ErrorKind::Unsupported));
    let result: regia_protocol::methods::DaemonStatus = client.request("daemon.status", &json!({})).await.unwrap();
    assert_eq!(result.last_host_seq, 8);
    server.await.unwrap();
}

#[tokio::test]
async fn disconnected_request_deadline_does_not_close_recovered_subscription_and_rpc() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (first_seen, first_wait) = tokio::sync::oneshot::channel();
    let (drop_first, drop_wait) = tokio::sync::oneshot::channel();
    let (second_seen, second_wait) = tokio::sync::oneshot::channel();
    let (answer, answer_wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut first, mut writer) = handshake(&listener).await;
        let sub = read(&mut first).await;
        send(&mut writer, ack(&sub, 0, 1)).await;
        let first_rpc = read(&mut first).await;
        assert_eq!(first_rpc["method"], "daemon.status");
        first_seen.send(()).unwrap();
        drop_wait.await.unwrap();
        drop(first);
        drop(writer);
        let (mut next, mut writer) = handshake(&listener).await;
        let sub = read(&mut next).await;
        send(&mut writer, ack(&sub, 0, 1)).await;
        let rpc = read(&mut next).await;
        assert_eq!(rpc["method"], "daemon.status");
        second_seen.send(()).unwrap();
        answer_wait.await.unwrap();
        send(&mut writer, status(&rpc, 42)).await;
    });
    let client = Client::new(Transport::Unix(path));
    let _stream = client.subscribe(Some(0)).await.unwrap();
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .request::<_, regia_protocol::methods::DaemonStatus>("daemon.status", &json!({}))
            .await
    });
    first_wait.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    drop_first.send(()).unwrap();
    assert!(matches!(first.await.unwrap(), Err(Error::Disconnected(_))));
    let mut health = client.health();
    health
        .wait_for(|h| matches!(h, regia_client::ConnectionHealth::Subscribed(2)))
        .await
        .unwrap();
    let second_client = client.clone();
    let second = tokio::spawn(async move {
        second_client
            .request::<_, regia_protocol::methods::DaemonStatus>("daemon.status", &json!({}))
            .await
    });
    second_wait.await.unwrap();
    tokio::time::advance(Duration::from_millis(9500)).await;
    answer.send(()).unwrap();
    assert_eq!(second.await.unwrap().unwrap().last_host_seq, 42);
    server.await.unwrap();
}

#[tokio::test]
async fn queued_request_expires_without_writing_after_held_handshake() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (hello_seen, hello_wait) = tokio::sync::oneshot::channel();
    let (release, release_wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        let hello = read(&mut lines).await;
        hello_seen.send(()).unwrap();
        release_wait.await.unwrap();
        send(&mut writer, json!({"jsonrpc":"2.0","id":hello["id"],"result":{"protocol":{"major":0,"minor":3},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}})).await;
        let request = read(&mut lines).await;
        assert_eq!(request["method"], "daemon.status");
        send(&mut writer, status(&request, 77)).await;
    });
    let client = Client::new(Transport::Unix(path)).with_handshake_timeout(Duration::from_secs(60));
    let expired_client = client.clone();
    let expired = tokio::spawn(async move {
        expired_client
            .request::<_, Value>(
                "thread.create",
                &json!({"command_id":"00000000-0000-0000-0000-000000000003"}),
            )
            .await
    });
    hello_wait.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(matches!(expired.await.unwrap(), Err(Error::Disconnected(_))));
    release.send(()).unwrap();
    let result: regia_protocol::methods::DaemonStatus = client.request("daemon.status", &json!({})).await.unwrap();
    assert_eq!(result.last_host_seq, 77);
    server.await.unwrap();
}
