#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "support/process_tree.rs"]
mod process_tree;

use regia_protocol::ids::TurnId;
use regia_providers::claude::ClaudeAdapter;
use regia_providers::codex::{CodexAdapter, CodexConfig};
use regia_providers::{ProviderAdapter, SessionContext, TurnInput};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hang_initialization.py")
}

async fn wait_for_tree(path: &Path) -> (u32, u32) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(data) = std::fs::read_to_string(path) {
                let ids: Vec<_> = data.split_whitespace().filter_map(|s| s.parse().ok()).collect();
                if ids.len() == 2 {
                    return (ids[0], ids[1]);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("provider did not receive request")
}

#[tokio::test]
async fn shutdown_reaps_codex_while_initialize_is_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let pids = tmp.path().join("pids");
    let _guard = process_tree::PidFileGuard(pids.clone());
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "python3".into(),
        args: vec![fixture().display().to_string(), pids.display().to_string()],
        ..CodexConfig::default()
    });
    let starter = adapter.clone();
    let cwd = tmp.path().to_path_buf();
    let start = tokio::spawn(async move { starter.start_session(SessionContext::new(cwd)).await });
    let (parent, child) = wait_for_tree(&pids).await;
    tokio::time::timeout(Duration::from_secs(5), adapter.shutdown())
        .await
        .unwrap();
    process_tree::assert_stopped_and_reaped(parent, child).await;
    assert!(start.await.unwrap().is_err());
    assert!(adapter.start_session(SessionContext::new(tmp.path())).await.is_err());
}

#[tokio::test]
async fn shutdown_reaps_claude_after_first_request() {
    let tmp = tempfile::tempdir().unwrap();
    let pids = tmp.path().join("pids");
    let _guard = process_tree::PidFileGuard(pids.clone());
    let adapter =
        ClaudeAdapter::with_program("python3").with_args([fixture().display().to_string(), pids.display().to_string()]);
    let session = adapter.start_session(SessionContext::new(tmp.path())).await.unwrap();
    session.send(TurnId::new(), TurnInput::new("hello")).await.unwrap();
    let (parent, child) = wait_for_tree(&pids).await;
    tokio::time::timeout(Duration::from_secs(5), adapter.shutdown())
        .await
        .unwrap();
    process_tree::assert_stopped_and_reaped(parent, child).await;
    assert!(adapter.start_session(SessionContext::new(tmp.path())).await.is_err());
}
