use regia_client::{Client, Transport};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

#[tokio::test]
async fn future_daemon_error_preserves_raw_kind_and_details() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let hello: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let response = json!({"jsonrpc":"2.0","id":hello["id"],"result":{"protocol":{"major":0,"minor":2},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}});
        write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let response = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32000,"message":"future_error","data":{"kind":"future_error","params":{"id":"abc"},"detail":"diagnostic"}}});
        write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
    });
    let client = Client::new(Transport::Unix(path));
    let result: Result<Value, _> =
        tokio::time::timeout(std::time::Duration::from_secs(5), client.request("test", &json!({})))
            .await
            .unwrap();
    let Err(regia_client::Error::Protocol(error)) = result else {
        panic!("expected protocol error")
    };
    assert_eq!(error.kind, regia_protocol::ErrorKind::Unknown);
    assert_eq!(error.raw_kind.as_deref(), Some("future_error"));
    assert_eq!(error.params["id"], "abc");
    assert_eq!(error.detail.as_deref(), Some("diagnostic"));
    server.await.unwrap();
}

#[tokio::test]
async fn fifty_concurrent_requests_share_one_connection_and_match_ids() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let hello: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let response = json!({"jsonrpc":"2.0","id":hello["id"],"result":{"protocol":{"major":0,"minor":2},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}});
        write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        let subscribe: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(subscribe["method"], "events.subscribe");
        let response = json!({"jsonrpc":"2.0","id":subscribe["id"],"result":{"after_host_seq":0,"replayed":0,"subscription_id":1}});
        write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        let mut requests = Vec::new();
        for _ in 0..50 {
            requests.push(serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap()).unwrap());
        }
        for request in requests.into_iter().rev() {
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":request["params"]});
            write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        }
    });
    let client = Client::new(Transport::Unix(path));
    let _subscription = client.subscribe(Some(0)).await.unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for number in 0..50 {
        let client = client.clone();
        tasks.spawn(async move {
            let result: Value = client.request("test", &json!({"number":number})).await.unwrap();
            assert_eq!(result["number"], number);
        });
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(task) = tasks.join_next().await {
            task.unwrap();
        }
    })
    .await
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn all_in_flight_requests_fail_on_disconnect() {
    let dir = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut lines = BufReader::new(read).lines();
        let hello: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let response = json!({"jsonrpc":"2.0","id":hello["id"],"result":{"protocol":{"major":0,"minor":2},"daemon_version":"test","host_id":"00000000-0000-0000-0000-000000000001","capabilities":[]}});
        write.write_all(format!("{response}\n").as_bytes()).await.unwrap();
        for _ in 0..50 {
            lines.next_line().await.unwrap().unwrap();
        }
    });
    let client = Client::new(Transport::Unix(path));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..50 {
        let client = client.clone();
        tasks.spawn(async move {
            let result: Result<Value, _> = client.request("test", &json!({})).await;
            assert!(matches!(result, Err(regia_client::Error::Disconnected(_))));
        });
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(task) = tasks.join_next().await {
            task.unwrap();
        }
    })
    .await
    .unwrap();
    server.await.unwrap();
}
