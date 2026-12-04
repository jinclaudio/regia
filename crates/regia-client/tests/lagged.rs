use regia_client::{Client, Transport};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

#[tokio::test]
async fn in_flight_request_reports_disconnected() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap().unwrap();
        let hello = json!({"jsonrpc":"2.0","id":1,"result":{"protocol":{"major":0,"minor":2},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}});
        write.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
    });
    let client = Client::new(Transport::Unix(path));
    let result: Result<Value, _> = client.request("thread.send", &json!({"text":"hello"})).await;
    assert!(matches!(result, Err(regia_client::Error::Disconnected(_))));
    server.await.unwrap();
}

#[tokio::test]
async fn incompatible_hello_returns_protocol_error() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap().unwrap();
        let error = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"protocol_incompatible","data":{"kind":"protocol_incompatible","params":{"daemon":{"major":1,"minor":0}}}}});
        write.write_all(format!("{error}\n").as_bytes()).await.unwrap();
    });
    let client = Client::new(Transport::Unix(path));
    assert!(
        matches!(client.hello().await, Err(regia_client::Error::Protocol(error)) if error.kind == regia_protocol::ErrorKind::ProtocolIncompatible)
    );
    server.await.unwrap();
}

#[tokio::test]
async fn lagged_replays_from_last_delivered_cursor() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut wait_release = Some(wait_release);
        for expected in [0, 1] {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            let _: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let hello = json!({"jsonrpc":"2.0","id":1,"result":{"protocol":{"major":0,"minor":2},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}});
            write.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
            let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["params"]["after_host_seq"], expected);
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":{"after_host_seq":expected,"replayed":0,"subscription_id":1}});
            let event = json!({"jsonrpc":"2.0","method":"event","params":{"subscription_id":1,"host_seq":expected+1,"thread_id":"00000000-0000-0000-0000-000000000002","thread_seq":expected+1,"ts_ms":0,"event":{"type":"text_delta","text":"x"}}});
            let lagged = json!({"jsonrpc":"2.0","method":"lagged","params":{"missed":1,"subscription_id":1}});
            write
                .write_all(format!("{response}\n{event}\n").as_bytes())
                .await
                .unwrap();
            if let Some(wait) = wait_release.take() {
                wait.await.unwrap();
                write.write_all(format!("{lagged}\n").as_bytes()).await.unwrap();
            }
        }
    });
    let client = Client::new(Transport::Unix(path));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    assert_eq!(stream.next().await.unwrap().host_seq, 1);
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
