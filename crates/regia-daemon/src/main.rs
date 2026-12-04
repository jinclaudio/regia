//! Local Regia daemon and stdio transport.
mod server;
mod transport;

use anyhow::{Result, bail};
use regia_core::Core;
use regia_providers::{ProviderAdapter, claude::ClaudeAdapter, codex::CodexAdapter};
use std::sync::Arc;
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve().await,
        Some("connect") => transport::bridge(transport::connect(&transport::runtime_dir()?).await?).await,
        _ => bail!("usage: regiad serve|connect"),
    }
}

async fn serve() -> Result<()> {
    let data_path = transport::data_path()?;
    let _state_lock = transport::lock_state(&data_path)?;
    let socket = transport::ServerSocket::bind(&transport::runtime_dir()?)?;
    let providers: Vec<Arc<dyn ProviderAdapter>> = if let Some(fake) = std::env::var_os("REGIA_FAKE_PROVIDER") {
        let adapter = if fake == "permission" {
            regia_providers::fake::FakeAdapter::new().with_plan(regia_providers::fake::FakePlan::permission(
                "shell",
                serde_json::json!({}),
            ))
        } else {
            regia_providers::fake::FakeAdapter::new()
        };
        vec![Arc::new(adapter)]
    } else {
        vec![Arc::new(ClaudeAdapter::new()), Arc::new(CodexAdapter::new())]
    };
    let core = Arc::new(Core::open(data_path, providers).await?);
    let started_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut clients = tokio::task::JoinSet::new();
    let commands = tokio_util::task::TaskTracker::new();
    loop {
        tokio::select! {
            accepted = socket.listener.accept() => {
                let (stream, _) = accepted?;
                let core = Arc::clone(&core);
                let shutdown = shutdown_tx.clone();
                let commands = commands.clone();
                clients.spawn(async move { let _ = server::connection_tracked(stream, core, shutdown, started_ms, commands).await; });
            }
            _ = signal.recv() => break,
            changed = shutdown_rx.changed() => { if changed.is_err() || *shutdown_rx.borrow() { break; } }
            Some(_) = clients.join_next(), if !clients.is_empty() => {},
        }
    }
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    commands.close();
    let shutdown_result = core.shutdown().await;
    if tokio::time::timeout(std::time::Duration::from_secs(5), commands.wait())
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for accepted commands to finish");
    }
    core.finalize_shutdown_commands().await?;
    shutdown_result?;
    Ok(())
}
