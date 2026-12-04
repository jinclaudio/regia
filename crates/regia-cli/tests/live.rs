#[path = "../../regia-daemon/src/server.rs"]
mod server;
use regia_core::Core;
use regia_providers::{
    ProviderAdapter,
    claude::ClaudeAdapter,
    codex::{CodexAdapter, CodexConfig},
};
use serde_json::Value;
use std::{os::unix::fs::PermissionsExt, process::Stdio, sync::Arc, time::Duration};
use tokio::{net::UnixListener, process::Command, sync::watch};
use tokio_util::task::TaskTracker;

async fn live(provider: &str, key: &str) {
    assert_eq!(std::env::var("REGIA_LIVE").as_deref(), Ok("1"), "set REGIA_LIVE=1");
    let dir = tempfile::Builder::new().prefix("rgl").tempdir_in("/tmp").unwrap();
    let home = std::env::var_os("HOME").expect("HOME is required");
    let (source, target) = if provider == "codex" {
        (
            std::path::PathBuf::from(&home).join(".codex/auth.json"),
            dir.path().join("codex/auth.json"),
        )
    } else {
        (
            std::path::PathBuf::from(&home).join(".claude/.credentials.json"),
            dir.path().join("claude/.credentials.json"),
        )
    };
    if std::env::var_os(key).is_none() {
        assert!(source.is_file(), "{key} or saved credentials are required");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(source, target).unwrap();
    }
    let script = dir.path().join("provider");
    let binary = if provider == "codex" { "codex" } else { "claude" };
    std::fs::write(&script, format!("#!/bin/sh\nexport HOME='{0}' CODEX_HOME='{0}/codex' CLAUDE_CONFIG_DIR='{0}/claude'\nexec {binary} \"$@\"\n", dir.path().display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let adapter: Arc<dyn ProviderAdapter> = if provider == "codex" {
        Arc::new(CodexAdapter::with_config(CodexConfig {
            program: script.to_string_lossy().into_owned(),
            model: Some("gpt-5.6-luna".into()),
            ..Default::default()
        }))
    } else {
        Arc::new(ClaudeAdapter::with_program(&script).with_args(["--model", "haiku"]))
    };
    let core = Arc::new(Core::open(dir.path().join("db"), vec![adapter]).await.unwrap());
    let socket = dir.path().join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (shutdown, _) = watch::channel(false);
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let core = core.clone();
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                let _ = server::connection_tracked(stream, core, shutdown, 0, TaskTracker::new()).await;
            });
        }
    });
    let base = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_regia"));
        cmd.args(["--json", "--socket", socket.to_str().unwrap()]);
        cmd
    };
    let created = base()
        .args([
            "thread",
            "new",
            "--provider",
            provider,
            "--cwd",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    let result: Value = serde_json::from_slice(&created.stdout).unwrap();
    let id = result["thread"]["thread_id"].as_str().unwrap();
    let child = base()
        .args(["thread", "send", id, "Reply OK."])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(120), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let diagnostics: Vec<_> = events
        .iter()
        .map(|e| {
            (
                &e["event"]["type"],
                &e["event"]["code"],
                &e["event"]["outcome"],
                &e["event"]["reason"],
            )
        })
        .collect();
    assert!(
        events.iter().any(|e| e["event"]["type"] == "text_delta"),
        "events: {diagnostics:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["event"]["type"] == "turn_end" && e["event"]["outcome"] == "completed")
    );
    server.abort();
}
#[tokio::test]
#[ignore]
async fn live_claude() {
    live("claude-code", "ANTHROPIC_API_KEY").await;
}
#[tokio::test]
#[ignore]
async fn live_codex() {
    live("codex", "OPENAI_API_KEY").await;
}
