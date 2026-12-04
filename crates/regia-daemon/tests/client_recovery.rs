use regia_client::{Client, Error, Transport};
use regia_protocol::{event::EventPayload, methods};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::{Child, Command};

fn spawn(root: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_regiad"))
        .arg("serve")
        .env("XDG_RUNTIME_DIR", root)
        .env("XDG_STATE_HOME", root)
        .env("REGIA_FAKE_PROVIDER", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}
async fn ready(path: &Path, child: &mut Child) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if tokio::net::UnixStream::connect(path).await.is_ok() {
                break;
            }
            assert!(child.try_wait().unwrap().is_none());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
async fn create(client: &Client, root: &Path) -> String {
    let value: Value = client
        .request(methods::THREAD_CREATE, &json!({"provider":"fake","cwd":root}))
        .await
        .unwrap();
    value["thread"]["thread_id"].as_str().unwrap().into()
}
async fn send(client: &Client, thread: &str) -> String {
    let value: Value = client
        .request(methods::THREAD_SEND, &json!({"thread_id":thread,"text":"hello"}))
        .await
        .unwrap();
    value["turn_id"].as_str().unwrap().into()
}
async fn through_end(stream: &mut regia_client::Subscription, turn: &str, seqs: &mut Vec<u64>) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let event = stream.next().await.unwrap();
            seqs.push(event.host_seq);
            if event.turn_id.map(|t| t.to_string()).as_deref() == Some(turn)
                && matches!(event.event.payload, EventPayload::TurnEnd { .. })
            {
                break;
            }
        }
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn sigkill_restarts_subscription_and_old_fake_session_reports_provider_error() {
    let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
    let socket = root.path().join("regia/regiad.sock");
    let mut daemon = spawn(root.path());
    ready(&socket, &mut daemon).await;
    let client = Client::new(Transport::Unix(socket.clone()));
    let mut stream = client.subscribe(Some(0)).await.unwrap();
    let thread = create(&client, root.path()).await;
    let turn = send(&client, &thread).await;
    let mut seqs = Vec::new();
    through_end(&mut stream, &turn, &mut seqs).await;
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
    let mut daemon = spawn(root.path());
    ready(&socket, &mut daemon).await;
    let producer = Client::new(Transport::Unix(socket));
    let old: Result<Value, _> = producer
        .request(methods::THREAD_SEND, &json!({"thread_id":thread,"text":"again"}))
        .await;
    assert!(
        matches!(old, Err(Error::Protocol(error)) if error.kind == regia_protocol::ErrorKind::ProviderUnavailable && error.params.get("reason") == Some(&json!("native_session_unknown")))
    );
    let new_thread = create(&producer, root.path()).await;
    let turn2 = send(&producer, &new_thread).await;
    through_end(&mut stream, &turn2, &mut seqs).await;
    assert_eq!(seqs.first(), Some(&1));
    assert!(seqs.windows(2).all(|s| s[0] + 1 == s[1]));
    let status: Value = producer.request(methods::DAEMON_STATUS, &json!({})).await.unwrap();
    assert_eq!(seqs.last().copied(), status["last_host_seq"].as_u64());
    let _: Value = producer.request(methods::DAEMON_SHUTDOWN, &json!({})).await.unwrap();
    daemon.wait().await.unwrap();
}
