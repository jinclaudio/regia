//! Real daemon backend. Framing and subscription recovery belong to regia-client.
use super::{Backend, CommandError, ConnectionState, Notification, ReceivedNotification};
use async_trait::async_trait;
use regia_client::{Client, ConnectionHealth, Error, Transport};
use regia_protocol::{ErrorKind, ProtocolError, methods::*};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{OnceCell, broadcast, mpsc, watch};

pub struct RealBackend {
    client: Client,
    started: OnceCell<()>,
    ordered_tx: mpsc::UnboundedSender<ReceivedNotification>,
    ordered_rx: Mutex<Option<mpsc::UnboundedReceiver<ReceivedNotification>>>,
    broadcast: broadcast::Sender<Notification>,
    connection: watch::Sender<ConnectionState>,
    autostart: bool,
    startup_error: Option<String>,
}

impl Default for RealBackend {
    fn default() -> Self {
        Self::new()
    }
}
impl RealBackend {
    pub fn new() -> Self {
        match Transport::default_socket() {
            Ok(transport) => Self::with_transport(transport, true),
            Err(error) => {
                let mut backend =
                    Self::with_transport(Transport::Unix(PathBuf::from("/nonexistent/regia/regiad.sock")), false);
                backend.startup_error = Some(error.to_string());
                backend.connection.send_replace(ConnectionState::DaemonUnavailable);
                backend
            }
        }
    }
    pub fn with_transport(transport: Transport, autostart: bool) -> Self {
        let can_autostart = autostart
            && matches!((&transport, Transport::default_socket()), (Transport::Unix(path), Ok(Transport::Unix(default))) if *path == default);
        let (ordered_tx, ordered_rx) = mpsc::unbounded_channel();
        let (broadcast, _) = broadcast::channel(256);
        let (connection, _) = watch::channel(ConnectionState::Connecting);
        Self {
            client: Client::new(transport),
            started: OnceCell::new(),
            ordered_tx,
            ordered_rx: Mutex::new(Some(ordered_rx)),
            broadcast,
            connection,
            autostart: can_autostart,
            startup_error: None,
        }
    }
    async fn start(&self) {
        if self.startup_error.is_some() {
            return;
        }
        self.started
            .get_or_init(|| async {
                let client = self.client.clone();
                let events = self.ordered_tx.clone();
                let broadcast = self.broadcast.clone();
                let connection = self.connection.clone();
                let autostart = self.autostart;
                tokio::spawn(async move {
                    supervise(client, events, broadcast, connection, autostart).await;
                });
            })
            .await;
    }
}
fn protocol_error(error: Error) -> ProtocolError {
    match error {
        Error::Protocol(error) => error,
        Error::Incompatible { .. } => ProtocolError::new(ErrorKind::ProtocolIncompatible),
        other => ProtocolError::new(ErrorKind::Internal).detail(other.to_string()),
    }
}
fn command_error(error: Error) -> CommandError {
    match error {
        Error::Disconnected(detail) if detail == "request timeout" || detail == "write timeout" => {
            CommandError::OutcomeUnknown(
                ProtocolError::new(ErrorKind::Internal).param("reason", "command_outcome_unknown"),
            )
        }
        Error::Connect(_) | Error::Disconnected(_) => CommandError::Disconnected,
        Error::Protocol(error) => CommandError::from_protocol(error, None),
        other => CommandError::from(protocol_error(other)),
    }
}
fn daemon_program() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("regiad");
        if sibling.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return sibling;
        }
    }
    PathBuf::from("regiad")
}
async fn supervise(
    client: Client,
    events: mpsc::UnboundedSender<ReceivedNotification>,
    broadcast: broadcast::Sender<Notification>,
    connection: watch::Sender<ConnectionState>,
    autostart: bool,
) {
    let mut delay = Duration::from_millis(100);
    let mut child: Option<(Arc<AtomicBool>, Instant)> = None;
    let mut was_connected = false;
    let mut subscribed_generation = None;
    let mut cursor = None;
    while !events.is_closed() {
        match client.hello().await {
            Ok(_) => match client.subscribe(cursor).await {
                Ok(mut stream) => {
                    if cursor.is_none()
                        && let Some(baseline) = stream.cursor()
                    {
                        let _ = events.send(ReceivedNotification {
                            notification: Notification::Baseline(baseline),
                            received: Instant::now(),
                        });
                        cursor = Some(baseline);
                    }
                    let mut health = client.health();
                    let current = *health.borrow_and_update();
                    if let ConnectionHealth::Subscribed(generation) = current {
                        if subscribed_generation != Some(generation) {
                            let _ = events.send(ReceivedNotification {
                                notification: Notification::Recovered(generation),
                                received: Instant::now(),
                            });
                        }
                        subscribed_generation = Some(generation);
                    }
                    connection.send_replace(if matches!(current, ConnectionHealth::Subscribed(_)) {
                        ConnectionState::Connected
                    } else {
                        ConnectionState::Reconnecting
                    });
                    was_connected = true;
                    delay = Duration::from_millis(100);
                    let mut tick = tokio::time::interval(Duration::from_secs(1));
                    let mut probe = None;
                    loop {
                        tokio::select! {
                            item = stream.next() => match item {
                                Ok(event) => {
                                    cursor = Some(event.host_seq);
                                    let notification = Notification::Event(Box::new(event));
                                    let _ = broadcast.send(notification.clone());
                                    if events.send(ReceivedNotification { notification, received: Instant::now() }).is_err() { return; }
                                }
                                Err(_) => break,
                            },
                            changed = health.changed() => {
                                if changed.is_err() { break; }
                                let current = *health.borrow_and_update();
                                if let ConnectionHealth::Subscribed(generation) = current {
                                    if subscribed_generation != Some(generation) {
                                        let _ = events.send(ReceivedNotification { notification: Notification::Recovered(generation), received: Instant::now() });
                                    }
                                    subscribed_generation = Some(generation);
                                }
                                connection.send_replace(if matches!(current, ConnectionHealth::Subscribed(_)) {
                                    ConnectionState::Connected
                                } else {
                                    ConnectionState::Reconnecting
                                });
                            }
                            _ = tick.tick(), if probe.is_none() => {
                                if events.is_closed() { return; }
                                let client = client.clone();
                                probe = Some(Box::pin(async move {
                                    client.request::<_, DaemonStatus>(DAEMON_STATUS, &serde_json::json!({})).await
                                }));
                            }
                            result = async { probe.as_mut().expect("probe exists").await }, if probe.is_some() => {
                                probe = None;
                                if result.is_err() {
                                    connection.send_replace(ConnectionState::Reconnecting);
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    connection.send_replace(ConnectionState::Reconnecting);
                }
            },
            Err(Error::Incompatible { .. }) => {
                connection.send_replace(ConnectionState::Offline {
                    reason: Some("protocol_incompatible".into()),
                });
                return;
            }
            Err(Error::Protocol(error)) if error.kind == ErrorKind::ProtocolIncompatible => {
                connection.send_replace(ConnectionState::Offline {
                    reason: Some("protocol_incompatible".into()),
                });
                return;
            }
            Err(Error::Connect(_)) => {
                let spawned = autostart && try_start(&mut child);
                connection.send_replace(if spawned {
                    if was_connected {
                        ConnectionState::Reconnecting
                    } else {
                        ConnectionState::Connecting
                    }
                } else {
                    ConnectionState::DaemonUnavailable
                });
            }
            Err(error) => {
                tracing::warn!(%error, "daemon connection failed");
                connection.send_replace(ConnectionState::Offline { reason: None });
            }
        }
        tokio::time::sleep(delay).await;
        delay = delay.saturating_mul(2).min(Duration::from_secs(5));
    }
}
fn try_start(child: &mut Option<(Arc<AtomicBool>, Instant)>) -> bool {
    use std::os::unix::process::CommandExt;
    if let Some((running, started)) = child {
        if running.load(Ordering::Acquire) {
            return true;
        }
        if started.elapsed() < Duration::from_secs(5) {
            return false;
        }
    }
    let state_dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")));
    let Some(log_dir) = state_dir.map(|dir| dir.join("regia")) else {
        tracing::error!("cannot determine daemon log directory");
        return false;
    };
    if let Err(error) = std::fs::create_dir_all(&log_dir) {
        tracing::error!(%error, "cannot create daemon log directory");
        return false;
    }
    let log = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("regiad.log"))
    {
        Ok(log) => log,
        Err(error) => {
            tracing::error!(%error, "cannot open daemon log");
            return false;
        }
    };
    let program = daemon_program();
    let spawn = |program: &std::path::Path| -> std::io::Result<std::process::Child> {
        std::process::Command::new(program)
            .arg("serve")
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(log.try_clone()?)
            .spawn()
    };
    let result = spawn(&program).or_else(|error| {
        if program != std::path::Path::new("regiad")
            && matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
            )
        {
            spawn(std::path::Path::new("regiad"))
        } else {
            Err(error)
        }
    });
    match result {
        Ok(mut process) => {
            let running = Arc::new(AtomicBool::new(true));
            *child = Some((running.clone(), Instant::now()));
            std::thread::spawn(move || {
                match process.wait() {
                    Ok(status) => tracing::info!(%status, "started daemon exited"),
                    Err(error) => tracing::error!(%error, "could not reap started daemon"),
                }
                running.store(false, Ordering::Release);
            });
            true
        }
        Err(error) => {
            tracing::error!(%error, "could not start daemon");
            false
        }
    }
}
#[async_trait]
impl Backend for RealBackend {
    async fn hello(&self, _: HelloParams) -> Result<HelloResult, ProtocolError> {
        if let Some(error) = &self.startup_error {
            return Err(ProtocolError::new(ErrorKind::Internal).detail(error.clone()));
        }
        self.start().await;
        let mut state = self.connection.subscribe();
        let ready = async {
            loop {
                let current = state.borrow_and_update().clone();
                match current {
                    ConnectionState::Connected => return Ok(()),
                    ConnectionState::Offline { reason: Some(reason) } if reason == "protocol_incompatible" => {
                        return Err(ProtocolError::new(ErrorKind::ProtocolIncompatible));
                    }
                    ConnectionState::DaemonUnavailable => {
                        return Err(ProtocolError::new(ErrorKind::Internal).detail("daemon unavailable"));
                    }
                    _ => {}
                }
                if state.changed().await.is_err() {
                    return Err(ProtocolError::new(ErrorKind::Internal).detail("connection monitor stopped"));
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ready)
            .await
            .map_err(|_| ProtocolError::new(ErrorKind::Internal).detail("daemon unavailable"))??;
        self.client.hello().await.map_err(protocol_error)
    }
    async fn list_workspaces(&self) -> Result<regia_protocol::methods::WorkspaceListResult, ProtocolError> {
        self.client
            .request(regia_protocol::methods::WORKSPACE_LIST, &serde_json::json!({}))
            .await
            .map_err(protocol_error)
    }
    async fn create_workspace(
        &self,
        params: regia_protocol::methods::WorkspaceCreateParams,
    ) -> Result<regia_protocol::methods::WorkspaceInfo, ProtocolError> {
        self.client
            .request(regia_protocol::methods::WORKSPACE_CREATE, &params)
            .await
            .map_err(protocol_error)
    }
    async fn create_thread(&self, p: ThreadCreateParams) -> Result<ThreadCreateResult, CommandError> {
        self.client.request(THREAD_CREATE, &p).await.map_err(command_error)
    }
    async fn rename_thread(&self, params: regia_protocol::methods::ThreadRenameParams) -> Result<(), CommandError> {
        let _: serde_json::Value = self
            .client
            .request(regia_protocol::methods::THREAD_RENAME, &params)
            .await
            .map_err(command_error)?;
        Ok(())
    }
    async fn archive_thread(&self, params: regia_protocol::methods::ThreadArchiveParams) -> Result<(), CommandError> {
        let _: serde_json::Value = self
            .client
            .request(regia_protocol::methods::THREAD_ARCHIVE, &params)
            .await
            .map_err(command_error)?;
        Ok(())
    }
    async fn auto_title_settings(&self) -> Result<regia_protocol::methods::AutoTitleSettings, ProtocolError> {
        self.client
            .request(regia_protocol::methods::SETTINGS_GET, &serde_json::json!({}))
            .await
            .map_err(protocol_error)
    }
    async fn set_auto_title(&self, enabled: bool) -> Result<regia_protocol::methods::AutoTitleSettings, ProtocolError> {
        self.client
            .request(
                regia_protocol::methods::SETTINGS_AUTO_TITLE,
                &regia_protocol::methods::AutoTitleSettings { enabled },
            )
            .await
            .map_err(protocol_error)
    }
    async fn list_threads(&self) -> Result<ThreadListResult, ProtocolError> {
        self.client
            .request(THREAD_LIST, &serde_json::json!({}))
            .await
            .map_err(protocol_error)
    }
    async fn get_thread(&self, p: ThreadRef) -> Result<ThreadInfo, ProtocolError> {
        self.client.request(THREAD_GET, &p).await.map_err(protocol_error)
    }
    async fn send(&self, p: ThreadSendParams) -> Result<ThreadSendResult, CommandError> {
        self.client.request(THREAD_SEND, &p).await.map_err(command_error)
    }
    async fn cancel_turn(&self, p: TurnCancelParams) -> Result<TurnCancelResult, CommandError> {
        self.client.request(TURN_CANCEL, &p).await.map_err(command_error)
    }
    async fn respond_permission(&self, p: PermissionRespondParams) -> Result<PermissionRespondResult, CommandError> {
        self.client.request(PERMISSION_RESPOND, &p).await.map_err(command_error)
    }
    async fn subscribe(&self, p: EventsSubscribeParams) -> Result<EventsSubscribeResult, ProtocolError> {
        Ok(EventsSubscribeResult {
            after_host_seq: p.after_host_seq.unwrap_or(0),
            replayed: 0,
            subscription_id: 0,
        })
    }
    async fn page_events(&self, p: EventsPageParams) -> Result<EventsPage, ProtocolError> {
        self.client.request(EVENTS_PAGE, &p).await.map_err(protocol_error)
    }
    async fn list_providers(&self) -> Result<ProviderListResult, ProtocolError> {
        self.client
            .request(PROVIDER_LIST, &serde_json::json!({}))
            .await
            .map_err(protocol_error)
    }
    fn notifications(&self) -> broadcast::Receiver<Notification> {
        self.broadcast.subscribe()
    }
    fn ordered_notifications(&self) -> mpsc::UnboundedReceiver<ReceivedNotification> {
        self.ordered_rx
            .lock()
            .expect("ordered receiver")
            .take()
            .expect("one desktop driver")
    }
    fn connection(&self) -> watch::Receiver<ConnectionState> {
        self.connection.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_timeout_is_outcome_unknown() {
        for detail in ["request timeout", "write timeout"] {
            let error = command_error(Error::Disconnected(detail.into()));
            assert!(matches!(error, CommandError::OutcomeUnknown(_)));
            assert!(error.retryable());
        }
        assert!(matches!(
            command_error(Error::Disconnected("connection closed".into())),
            CommandError::Disconnected
        ));
    }
}
