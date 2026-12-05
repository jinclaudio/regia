//! Core storage execution and event publication.
//!
//! SQLite writes run on a dedicated thread. The bounded queue applies backpressure
//! without blocking Tokio worker threads, and publication happens only after commit.

use std::path::PathBuf;
use std::thread;

use anyhow::{Context, Result, anyhow};
use regia_protocol::event::EventEnvelope;
use regia_storage::{NewEvent, Store};
use tokio::sync::{broadcast, mpsc, oneshot};

type Job = Box<dyn FnOnce(&mut Store, &broadcast::Sender<EventEnvelope>) + Send>;

/// Handle to the single storage writer. Clones share the same bounded queue.
#[derive(Clone)]
pub struct StorageWriter {
    sender: mpsc::Sender<Job>,
    events: broadcast::Sender<EventEnvelope>,
}

impl StorageWriter {
    /// Open the database and recover interrupted turns before accepting jobs.
    pub async fn open(path: PathBuf, queue_capacity: usize, event_capacity: usize) -> Result<Self> {
        if queue_capacity == 0 || event_capacity == 0 {
            return Err(anyhow!("channel capacities must be nonzero"));
        }
        let (sender, mut receiver) = mpsc::channel::<Job>(queue_capacity);
        let (events, _) = broadcast::channel(event_capacity);
        let worker_events = events.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        thread::Builder::new()
            .name("regia-storage-writer".into())
            .spawn(move || {
                let result = Store::open(path).and_then(|mut store| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(i64::MAX as u128) as i64;
                    store.recover_interrupted(now, "daemon_restart")?;
                    store.recover_pending_creates()?;
                    Ok(store)
                });
                match result {
                    Ok(mut store) => {
                        if ready_tx.send(Ok(())).is_err() {
                            return;
                        }
                        while let Some(job) = receiver.blocking_recv() {
                            job(&mut store, &worker_events);
                        }
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                }
            })
            .context("spawn storage writer")?;
        ready_rx.await.context("storage writer stopped during startup")??;
        Ok(Self { sender, events })
    }

    /// Run a storage operation on the writer thread.
    pub async fn execute<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> regia_storage::Result<T> + Send + 'static,
    {
        self.submit(move |store, _| operation(store)).await
    }

    async fn submit<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store, &broadcast::Sender<EventEnvelope>) -> regia_storage::Result<T> + Send + 'static,
    {
        let (reply, result) = oneshot::channel();
        self.sender
            .send(Box::new(move |store, events| {
                let _ = reply.send(operation(store, events));
            }))
            .await
            .map_err(|_| anyhow!("storage writer stopped"))?;
        Ok(result.await.context("storage writer dropped response")??)
    }

    /// Commit events and publish the redacted, sequenced envelopes in commit order.
    pub async fn append(&self, batch: Vec<NewEvent>) -> Result<Vec<EventEnvelope>> {
        self.submit(move |store, events| {
            let committed = store.append(batch)?;
            for event in &committed {
                let _ = events.send(event.clone());
            }
            Ok(committed)
        })
        .await
    }

    /// Subscribe before reading history, so concurrent commits are buffered.
    /// Callers must discard buffered events at or below their last replayed cursor.
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.events.subscribe()
    }

    pub fn subscriber_count(&self) -> usize {
        self.events.receiver_count()
    }
}

/// Bounded pool of SQLite connections opened with read-only flags.
#[derive(Clone)]
pub struct ReadPool {
    connections: std::sync::Arc<std::sync::Mutex<Vec<rusqlite::Connection>>>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}

impl ReadPool {
    async fn open(path: PathBuf, size: usize) -> Result<Self> {
        if size == 0 {
            return Err(anyhow!("read pool size must be nonzero"));
        }
        let connections = tokio::task::spawn_blocking(move || -> Result<Vec<rusqlite::Connection>> {
            (0..size)
                .map(|_| {
                    let connection = rusqlite::Connection::open_with_flags(
                        &path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )?;
                    connection.busy_timeout(std::time::Duration::from_secs(10))?;
                    Ok(connection)
                })
                .collect()
        })
        .await??;
        Ok(Self {
            connections: std::sync::Arc::new(std::sync::Mutex::new(connections)),
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(size)),
        })
    }

    pub async fn execute<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    {
        let permit = self.permits.clone().acquire_owned().await?;
        let pool = self.connections.clone();
        tokio::task::spawn_blocking(move || {
            let conn = pool
                .lock()
                .expect("read pool poisoned")
                .pop()
                .expect("read pool permit");
            let result = operation(&conn);
            pool.lock().expect("read pool poisoned").push(conn);
            drop(permit);
            result
        })
        .await?
    }
}

use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
use regia_protocol::ids::{HostId, PermissionRequestId, ThreadId, TurnId};
use regia_protocol::methods::{ThreadInfo, ThreadStatus};
use regia_providers::{ProviderAdapter, ProviderError, Session, SessionContext, TurnInput};
use regia_storage::NewNativeEvent;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

fn compact_title(text: &str, chinese: bool) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .trim_matches(['\"', '\'', '“', '”', '「', '」']);
    if chinese {
        line.chars().take(16).collect()
    } else {
        line.split_whitespace().take(6).collect::<Vec<_>>().join(" ")
    }
}

async fn generate_title(user: &str, reply: &str, turn_id: TurnId) -> String {
    generate_title_with_program("claude", user, reply, turn_id).await
}

async fn generate_title_with_program(program: &str, user: &str, reply: &str, turn_id: TurnId) -> String {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;
    let chinese = user.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch));
    let fallback = compact_title(user, chinese);
    let directory = std::env::temp_dir().join(format!("regia-title-{turn_id}"));
    if tokio::fs::create_dir(&directory).await.is_err() {
        return fallback;
    }
    let result = async {
        let mut child = tokio::process::Command::new(program)
            .args(["-p", "--model", "claude-haiku-5-5", "--tools", "", "--strict-mcp-config", "--mcp-config", r#"{"mcpServers":{}}"#, "--no-session-persistence", "--disable-slash-commands", "--settings", r#"{"disableAllHooks":true}"#,
                "--system-prompt", "Generate only a short conversation title in the user's language. Maximum 16 Chinese characters or 6 English words. No quotes or explanation."])
            .current_dir(&directory).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().ok()?;
        let mut input = child.stdin.take()?;
        input
            .write_all(format!("Create a concise title for this conversation. Do not answer the message. Return only the title.\n\n<user_message>\n{user}\n</user_message>\n<assistant_reply>\n{reply}\n</assistant_reply>\n\nTitle:").as_bytes())
            .await
            .ok()?;
        drop(input);
        let output = child.wait_with_output().await.ok()?;
        if !output.status.success() {
            return None;
        }
        let title = compact_title(&String::from_utf8_lossy(&output.stdout), chinese);
        let title_has_chinese = title.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch));
        (!title.is_empty() && title_has_chinese == chinese).then_some(title)
    };
    let title = tokio::time::timeout(std::time::Duration::from_secs(30), result)
        .await
        .ok()
        .flatten()
        .unwrap_or(fallback);
    let _ = tokio::fs::remove_dir_all(&directory).await;
    title
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn complete_known_command(
    store: &mut Store,
    id: &str,
    method: &str,
    value: &serde_json::Value,
) -> regia_storage::Result<serde_json::Value> {
    match store.reserve_command(id, method, now_ms())? {
        regia_storage::CommandReservation::Completed(saved) => Ok(saved),
        _ => store.complete_command(id, method, value),
    }
}

fn validate_permission_mode(provider: &str, mode: Option<&str>) -> Result<()> {
    let Some(mode) = mode else { return Ok(()) };
    let valid = match provider {
        "claude-code" => matches!(
            mode,
            "default" | "manual" | "acceptEdits" | "auto" | "bypassPermissions" | "dontAsk" | "plan"
        ),
        "codex" => matches!(mode, "default" | "read-only" | "ask" | "auto-edit" | "full-access"),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(
            regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::InvalidParams)
                .param("reason", "invalid_permission_mode")
                .into(),
        )
    }
}

fn provider_rejected_send(error: &ProviderError) -> bool {
    match error {
        ProviderError::Unsupported { .. }
        | ProviderError::UnsupportedWithReason { .. }
        | ProviderError::TurnInProgress { .. }
        | ProviderError::TurnInProgressUnknown
        | ProviderError::NoActiveTurn
        | ProviderError::TurnMismatch { .. }
        | ProviderError::TurnNotRunning { .. }
        | ProviderError::AlreadyDecided { .. }
        | ProviderError::UnknownSession { .. }
        | ProviderError::SessionBusy { .. } => true,
        ProviderError::Unavailable { .. }
        | ProviderError::CancelNotRegistered { .. }
        | ProviderError::Crashed { .. }
        | ProviderError::Internal { .. } => false,
    }
}

struct ManagedSession {
    provider: String,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
    session: Arc<Session>,
    task: tokio::task::JoinHandle<()>,
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
    barrier: mpsc::UnboundedSender<oneshot::Sender<()>>,
    forward_barrier: mpsc::UnboundedSender<oneshot::Sender<()>>,
    observed: Arc<std::sync::Mutex<HashMap<TurnId, bool>>>,
    event_gate: Arc<Mutex<()>>,
    overflow: tokio::sync::watch::Receiver<Option<TurnId>>,
    accepting: Arc<std::sync::Mutex<Option<TurnId>>>,
    invalid: Arc<std::sync::atomic::AtomicBool>,
}

/// Maximum events and serialized payload bytes buffered per provider session.
pub const DEFAULT_EVENT_BUFFER_ITEMS: usize = 4096;
pub const DEFAULT_EVENT_BUFFER_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct EventBufferLimits {
    pub items: usize,
    pub bytes: usize,
}

impl Default for EventBufferLimits {
    fn default() -> Self {
        Self {
            items: DEFAULT_EVENT_BUFFER_ITEMS,
            bytes: DEFAULT_EVENT_BUFFER_BYTES,
        }
    }
}

struct TurnObservation {
    turns: Arc<std::sync::Mutex<HashMap<TurnId, bool>>>,
    turn: TurnId,
}

impl Drop for TurnObservation {
    fn drop(&mut self) {
        self.turns.lock().unwrap().remove(&self.turn);
    }
}

/// A prior execution may have reached the provider, so it cannot be retried safely.
#[derive(Debug)]
pub struct CommandOutcomeUnknown {
    pub command_id: String,
}

impl std::fmt::Display for CommandOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command {} outcome is unknown", self.command_id)
    }
}
impl std::error::Error for CommandOutcomeUnknown {}

/// Coordinates providers, durable storage and live event delivery.
pub struct Core {
    store: StorageWriter,
    readers: ReadPool,
    host_id: HostId,
    providers: HashMap<String, Arc<dyn ProviderAdapter>>,
    sessions: Mutex<HashMap<ThreadId, ManagedSession>>,
    setup: tokio::sync::RwLock<()>,
    thread_setup: Mutex<HashMap<ThreadId, Arc<Mutex<()>>>>,
    commands: Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>,
    turn_locks: Mutex<HashMap<ThreadId, Arc<Mutex<()>>>>,
    stopping: std::sync::atomic::AtomicBool,
    stop_signal: tokio::sync::watch::Sender<bool>,
    event_buffer_limits: EventBufferLimits,
    known_commands: Arc<std::sync::Mutex<HashMap<String, (&'static str, serde_json::Value)>>>,
}

impl Core {
    async fn command_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut commands = self.commands.lock().await;
        commands.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = commands.get(id).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        commands.insert(id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub async fn open(path: PathBuf, providers: Vec<Arc<dyn ProviderAdapter>>) -> Result<Self> {
        Self::open_with_event_buffer_limits(path, providers, EventBufferLimits::default()).await
    }

    pub async fn open_with_event_buffer_limits(
        path: PathBuf,
        providers: Vec<Arc<dyn ProviderAdapter>>,
        event_buffer_limits: EventBufferLimits,
    ) -> Result<Self> {
        if event_buffer_limits.items == 0 || event_buffer_limits.bytes == 0 {
            return Err(anyhow!("event buffer limits must be nonzero"));
        }
        let store = StorageWriter::open(path.clone(), 256, 1024).await?;
        let host_id = store.execute(|store| store.ensure_host_id(HostId::new)).await?;
        let readers = ReadPool::open(path, 4).await?;
        Ok(Self {
            store,
            readers,
            host_id,
            providers: providers.into_iter().map(|p| (p.id().to_owned(), p)).collect(),
            sessions: Mutex::new(HashMap::new()),
            setup: tokio::sync::RwLock::new(()),
            thread_setup: Mutex::new(HashMap::new()),
            commands: Mutex::new(HashMap::new()),
            turn_locks: Mutex::new(HashMap::new()),
            stopping: std::sync::atomic::AtomicBool::new(false),
            stop_signal: tokio::sync::watch::channel(false).0,
            event_buffer_limits,
            known_commands: Arc::new(std::sync::Mutex::new(HashMap::new())),
        })
    }

    pub fn store(&self) -> &StorageWriter {
        &self.store
    }
    pub fn readers(&self) -> &ReadPool {
        &self.readers
    }
    pub fn host_id(&self) -> HostId {
        self.host_id
    }
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.store.subscribe()
    }

    pub async fn update_thread(
        &self,
        command_id: regia_protocol::CommandId,
        thread_id: ThreadId,
        title: Option<String>,
        archive: bool,
    ) -> Result<()> {
        if !archive && title.as_deref().is_none_or(|title| title.trim().is_empty()) {
            return Err(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::InvalidParams).into());
        }
        self.store
            .submit(move |store, events| {
                let outcome = store.update_thread_command(command_id, thread_id, title, archive, now_ms())?;
                if !outcome.replayed {
                    let _ = events.send(outcome.value);
                }
                Ok(())
            })
            .await
    }

    pub async fn create_thread(&self, provider: &str, cwd: PathBuf, title: Option<String>) -> Result<ThreadInfo> {
        self.create_thread_inner(provider, cwd, title, None, (None, None, None))
            .await
    }

    async fn create_thread_inner(
        &self,
        provider: &str,
        cwd: PathBuf,
        title: Option<String>,
        command: Option<(String, ThreadId)>,
        options: (Option<String>, Option<String>, Option<String>),
    ) -> Result<ThreadInfo> {
        let _setup = self.setup.read().await;
        if self.stopping.load(std::sync::atomic::Ordering::Acquire) {
            return Err(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::ShuttingDown).into());
        }
        if !cwd.is_dir() {
            return Err(
                regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::WorkspaceNotFound)
                    .param("path", cwd.to_string_lossy().to_string())
                    .into(),
            );
        }
        validate_permission_mode(provider, options.2.as_deref())?;
        let adapter = self.providers.get(provider).ok_or_else(|| ProviderError::Unavailable {
            detail: format!("unknown provider: {provider}"),
        })?;
        let mut ctx = SessionContext::new(cwd.clone());
        ctx.title = title.clone();
        ctx.model = options.0.clone();
        ctx.effort = options.1.clone();
        ctx.permission_mode = options.2.clone();
        let mut stop = self.stop_signal.subscribe();
        let session = tokio::select! {
            result = adapter.start_session(ctx) => result?,
            _ = stop.wait_for(|stopping| *stopping) => return Err(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::ShuttingDown).into()),
        };
        let now = now_ms();
        let info = ThreadInfo {
            workspace_id: None,
            model: options.0.clone(),
            effort: options.1.clone(),
            permission_mode: options.2.clone(),
            thread_id: command.as_ref().map_or_else(ThreadId::new, |(_, id)| *id),
            provider: provider.to_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            title,
            status: ThreadStatus::Idle,
            active_turn: None,
            created_ms: now,
            last_activity_ms: now,
            last_thread_seq: 0,
        };
        let copy = info.clone();
        if let Some((id, _)) = command {
            let saved = self
                .store
                .execute(move |store| store.create_thread_and_complete(&id, &copy))
                .await?;
            let result: regia_protocol::methods::ThreadCreateResult = serde_json::from_value(saved)?;
            if let Err(error) = self
                .install_configured_session(
                    info.thread_id,
                    provider.to_owned(),
                    session,
                    options.0,
                    options.1,
                    options.2,
                )
                .await
            {
                tracing::warn!(%error, "created thread session installation failed");
            }
            return Ok(result.thread);
        }
        self.store.execute(move |store| store.create_thread(&copy)).await?;
        let thread_id = info.thread_id;
        let info = self
            .readers
            .execute(move |conn| Ok(regia_storage::ReadStore::new(conn).thread(thread_id)?))
            .await?
            .ok_or(regia_storage::StorageError::ThreadNotFound(thread_id))?;
        self.install_configured_session(
            info.thread_id,
            provider.to_owned(),
            session,
            options.0,
            options.1,
            options.2,
        )
        .await?;
        Ok(info)
    }

    #[cfg(test)]
    async fn install_session(&self, thread_id: ThreadId, provider: String, session: Session) -> Result<()> {
        self.install_configured_session(thread_id, provider, session, None, None, None)
            .await
    }

    async fn install_configured_session(
        &self,
        thread_id: ThreadId,
        provider: String,
        mut session: Session,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: Option<String>,
    ) -> Result<()> {
        let managed_provider = provider.clone();
        if let Some(id) = session.native_session_id() {
            let name = provider.clone();
            self.store
                .execute(move |store| store.set_native_session(thread_id, &name, &id, now_ms()))
                .await?;
        }
        let mut stream = session
            .take_stream()
            .ok_or_else(|| anyhow!("session stream unavailable"))?;
        stream.set_limits(self.event_buffer_limits.items, self.event_buffer_limits.bytes);
        let mut provider_overflow = stream.overflow_receiver();
        let session = Arc::new(session);
        let failed_session = Arc::downgrade(&session);
        let invalid = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let forwarding_invalid = invalid.clone();
        // Drain the bounded provider stream even while persistence is paused for
        // turn acceptance, so an eager provider cannot block its own send reply.
        let limits = self.event_buffer_limits;
        let (buffer_tx, mut buffered) = mpsc::channel(limits.items);
        let bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queued_bytes = bytes.clone();
        let (overflow_tx, overflow) = tokio::sync::watch::channel(None);
        let overflowed = Arc::new(std::sync::Mutex::new(std::collections::HashSet::<TurnId>::new()));
        let dropped_turns = overflowed.clone();
        let accepting = Arc::new(std::sync::Mutex::new(None::<TurnId>));
        let observed = Arc::new(std::sync::Mutex::new(HashMap::<TurnId, bool>::new()));
        let forwarding_observed = observed.clone();
        let forwarding_accepting = accepting.clone();
        let overflow_lookup = self.store.clone();
        let (forward_barrier, mut forward_barriers) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        tokio::spawn(async move {
            let enqueue = |item: regia_providers::AdapterEvent| async {
                if let Some(turn) = item.turn_id
                    && let Some(seen) = forwarding_observed.lock().unwrap().get_mut(&turn)
                {
                    *seen = true;
                }
                if item
                    .turn_id
                    .is_some_and(|turn| dropped_turns.lock().unwrap().contains(&turn))
                {
                    return;
                }
                if forwarding_accepting.lock().unwrap().is_none() {
                    let _ = buffer_tx.send((item, 0)).await;
                    return;
                }
                let size = serde_json::to_vec(&item.event)
                    .map_or(usize::MAX, |v| v.len())
                    .saturating_add(item.native.as_ref().map_or(0, |native| {
                        native
                            .provider
                            .len()
                            .saturating_add(serde_json::to_vec(&native.raw).map_or(usize::MAX, |v| v.len()))
                    }));
                let mut ordinary = None;
                {
                    let accepting = forwarding_accepting.lock().unwrap();
                    if let Some(turn) = *accepting {
                        #[allow(deprecated)]
                        let reserved = queued_bytes
                            .fetch_update(
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Acquire,
                                |current| current.checked_add(size).filter(|total| *total <= limits.bytes),
                            )
                            .is_ok();
                        let sent = reserved && buffer_tx.try_send((item, size)).is_ok();
                        if !sent {
                            if reserved {
                                queued_bytes.fetch_sub(size, std::sync::atomic::Ordering::AcqRel);
                            }
                            forwarding_invalid.store(true, std::sync::atomic::Ordering::Release);
                            dropped_turns.lock().unwrap().insert(turn);
                            overflow_tx.send_replace(Some(turn));
                        }
                    } else {
                        ordinary = Some(item);
                    }
                }
                if let Some(item) = ordinary {
                    let _ = buffer_tx.send((item, 0)).await;
                }
            };
            loop {
                tokio::select! {
                    biased;
                    result = async { provider_overflow.wait_for(|value| value.is_some()).await.map(|value| *value) } => {
                        if let Ok(value) = result {
                            forwarding_invalid.store(true, std::sync::atomic::Ordering::Release);
                            let mut turn = (*forwarding_accepting.lock().unwrap()).or(value.flatten());
                            if turn.is_none() {
                                turn = overflow_lookup.execute(move |store| store.running_turn(thread_id)).await.ok().flatten().map(|active| active.turn_id);
                            }
                            if let Some(turn) = turn {
                                dropped_turns.lock().unwrap().insert(turn);
                                overflow_tx.send_replace(Some(turn));
                            }
                            if let Some(session) = failed_session.upgrade() {
                                tokio::spawn(async move {
                                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.force_terminate()).await;
                                });
                            }
                        }
                        break;
                    }
                    Some(reply) = forward_barriers.recv() => {
                        let count = stream.pending_len();
                        for _ in 0..count {
                            let Some(item) = stream.recv().await else { return };
                            enqueue(item).await;
                        }
                        let _ = reply.send(());
                    }
                    item = stream.recv() => {
                        let Some(item) = item else { break };
                        enqueue(item).await;
                    }
                }
            }
        });
        let event_gate = Arc::new(Mutex::new(()));
        let stream_gate = event_gate.clone();
        let overflow_session = Arc::downgrade(&session);
        let overflow_gate = event_gate.clone();
        let overflow_writer = self.store.clone();
        let mut overflow_watch = overflow.clone();
        tokio::spawn(async move {
            let turn = match overflow_watch.wait_for(|turn| turn.is_some()).await {
                Ok(turn) => *turn,
                Err(_) => None,
            };
            let Some(turn) = turn else { return };
            let _gate = overflow_gate.lock().await;
            let running = overflow_writer
                .execute(move |store| store.running_turn(thread_id))
                .await;
            if matches!(running, Ok(Some(ref active)) if active.turn_id == turn) {
                let result = overflow_writer
                    .submit(move |store, events| {
                        for event in store.fail_turn_with_error(thread_id, turn, now_ms(), "event_buffer_overflow")? {
                            let _ = events.send(event);
                        }
                        Ok(())
                    })
                    .await;
                if let Err(error) = result {
                    tracing::error!(%error, "failed to persist overflow terminal");
                }
                if let Some(session) = overflow_session.upgrade() {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.force_terminate()).await;
                }
            }
        });
        let writer = self.store.clone();
        let shutting_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = shutting_down.clone();
        let (barrier, mut barriers) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let stream_observed = observed.clone();
        let task = tokio::spawn(async move {
            let mut pending_barrier: Option<(usize, oneshot::Sender<()>)> = None;
            loop {
                let (mut item, size) = if pending_barrier.is_some() {
                    match buffered.recv().await {
                        Some(item) => item,
                        None => break,
                    }
                } else {
                    tokio::select! {
                        biased;
                        Some(response) = barriers.recv() => {
                            let count = buffered.len();
                            if count == 0 {
                                let _ = response.send(());
                            } else {
                                pending_barrier = Some((count, response));
                            }
                            continue;
                        },
                        item = buffered.recv() => match item {
                            Some(item) => item,
                            None => break,
                        },
                    }
                };
                let _gate = stream_gate.lock().await;
                bytes.fetch_sub(size, std::sync::atomic::Ordering::AcqRel);
                if item
                    .turn_id
                    .is_some_and(|turn| overflowed.lock().unwrap().contains(&turn))
                {
                    if let Some((remaining, _)) = &mut pending_barrier {
                        *remaining -= 1;
                        if *remaining == 0 {
                            let (_, response) = pending_barrier.take().unwrap();
                            let _ = response.send(());
                        }
                    }
                    continue;
                }
                if let Some(turn) = item.turn_id
                    && let Some(seen) = stream_observed.lock().unwrap().get_mut(&turn)
                {
                    *seen = true;
                }
                if stopping.load(std::sync::atomic::Ordering::Acquire)
                    && let EventPayload::TurnEnd { outcome, reason } = &mut item.event.payload
                {
                    *outcome = TurnOutcome::Interrupted;
                    *reason = Some("daemon_shutdown".into());
                }
                let terminal = matches!(item.event.payload, EventPayload::TurnEnd { .. });
                let title_turn = if matches!(
                    item.event.payload,
                    EventPayload::TurnEnd {
                        outcome: TurnOutcome::Completed,
                        ..
                    }
                ) {
                    item.turn_id
                } else {
                    None
                };
                let result = writer
                    .submit({
                        let provider = provider.clone();
                        move |store, events| {
                            let now = now_ms();
                            let native = item.native.take().map(|native| NewNativeEvent {
                                thread_id,
                                turn_id: item.turn_id,
                                provider: native.provider,
                                ts_ms: now,
                                raw: native.raw,
                            });
                            let event = store.append_provider_event(
                                &provider,
                                NewEvent {
                                    thread_id,
                                    turn_id: item.turn_id,
                                    ts_ms: now,
                                    event: item.event,
                                },
                                native,
                            )?;
                            let _ = events.send(event);
                            Ok(())
                        }
                    })
                    .await;
                if let Some((remaining, _)) = &mut pending_barrier {
                    *remaining -= 1;
                    if *remaining == 0 {
                        let (_, response) = pending_barrier.take().unwrap();
                        let _ = response.send(());
                    }
                }
                if let Err(error) = result {
                    if terminal
                        && matches!(
                            error.downcast_ref::<regia_storage::StorageError>(),
                            Some(regia_storage::StorageError::TurnNotRunning(_))
                        )
                    {
                        tracing::warn!(%error, "ignoring duplicate turn terminal event");
                        continue;
                    }
                    tracing::error!(%error, "failed to persist provider event");
                    break;
                }
                if let Some(turn_id) = title_turn {
                    let title_writer = writer.clone();
                    tokio::spawn(async move {
                        if let Ok(Some((user, reply))) = title_writer
                            .execute(move |store| store.claim_auto_title(thread_id, turn_id))
                            .await
                        {
                            let title = generate_title(&user, &reply, turn_id).await;
                            if !title.is_empty() {
                                let _ = title_writer
                                    .submit(move |store, events| {
                                        if let Some(event) = store.apply_auto_title(thread_id, title, now_ms())? {
                                            let _ = events.send(event);
                                        }
                                        Ok(())
                                    })
                                    .await;
                            }
                        }
                    });
                }
            }
        });
        self.sessions.lock().await.insert(
            thread_id,
            ManagedSession {
                provider: managed_provider,
                model,
                effort,
                permission_mode,
                session,
                task,
                shutting_down,
                barrier,
                forward_barrier,
                observed,
                event_gate,
                overflow,
                accepting,
                invalid,
            },
        );
        Ok(())
    }

    async fn ensure_session(
        &self,
        thread_id: ThreadId,
        options: Option<(Option<String>, Option<String>, Option<String>)>,
    ) -> Result<()> {
        let thread_lock = self.thread_setup.lock().await.entry(thread_id).or_default().clone();
        let _thread_setup = thread_lock.lock().await;
        let _setup = self.setup.read().await;
        if self.stopping.load(std::sync::atomic::Ordering::Acquire) {
            return Err(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::ShuttingDown).into());
        }
        let mut selected = options.unwrap_or_default();
        let needs_restart = {
            let sessions = self.sessions.lock().await;
            if let Some(managed) = sessions.get(&thread_id) {
                if selected.0.is_none() {
                    selected.0 = managed.model.clone();
                }
                if selected.1.is_none() {
                    selected.1 = managed.effort.clone();
                }
                if selected.2.is_none() {
                    selected.2 = managed.permission_mode.clone();
                }
                (managed.provider == regia_providers::claude::PROVIDER_ID
                    && (managed.model != selected.0 || managed.effort != selected.1))
                    || managed.permission_mode != selected.2
            } else {
                false
            }
        };
        if needs_restart
            && self
                .store
                .execute(move |store| store.running_turn(thread_id))
                .await?
                .is_some()
        {
            return Err(regia_storage::StorageError::TurnInProgress(thread_id).into());
        }
        let stale = {
            let mut sessions = self.sessions.lock().await;
            match sessions.get(&thread_id) {
                Some(managed) if !needs_restart && !managed.invalid.load(std::sync::atomic::Ordering::Acquire) => {
                    return Ok(());
                }
                Some(_) => sessions.remove(&thread_id),
                None => None,
            }
        };
        if let Some(managed) = stale {
            let terminated = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                managed.session.force_terminate().await?;
                // Reaping the process is not enough: the provider pump owns
                // the native-session lease until its task has also exited.
                managed.session.close().await
            })
            .await
            .map_err(|_| ProviderError::unavailable("timed out terminating invalid session"))
            .and_then(|result| result);
            if let Err(error) = terminated {
                self.sessions.lock().await.insert(thread_id, managed);
                return Err(error.into());
            }
            managed.task.abort();
            let _ = managed.task.await;
        }
        let (info, native) = self
            .store
            .execute(move |store| Ok((store.thread(thread_id)?, store.native_session(thread_id)?)))
            .await?;
        let info = info.ok_or(regia_storage::StorageError::ThreadNotFound(thread_id))?;
        if selected.0.is_none() {
            selected.0 = info.model.clone();
        }
        if selected.1.is_none() {
            selected.1 = info.effort.clone();
        }
        if selected.2.is_none() {
            selected.2 = info.permission_mode.clone();
        }
        let adapter = self
            .providers
            .get(&info.provider)
            .ok_or_else(|| ProviderError::Unavailable {
                detail: format!("unknown provider: {}", info.provider),
            })?;
        let mut context = SessionContext::new(info.cwd);
        context.title = info.title;
        context.resume = native;
        context.model = selected.0.clone();
        context.effort = selected.1.clone();
        context.permission_mode = selected.2.clone();
        let mut stop = self.stop_signal.subscribe();
        let session = tokio::select! {
            result = async {
                if context.resume.is_some() {
                    adapter.resume_session(context).await.map_err(|error| match error {
                        ProviderError::UnknownSession { native_session_id } => anyhow::Error::from(
                            regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::ProviderUnavailable)
                                .param("provider", info.provider.clone())
                                .param("reason", "native_session_unknown")
                                .param("native_session_id", native_session_id),
                        ),
                        other => other.into(),
                    })
                } else {
                    adapter.start_session(context).await.map_err(anyhow::Error::from)
                }
            } => result?,
            _ = stop.wait_for(|stopping| *stopping) => return Err(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::ShuttingDown).into()),
        };
        self.install_configured_session(thread_id, info.provider, session, selected.0, selected.1, selected.2)
            .await
    }

    async fn turn_lock(&self, thread_id: ThreadId) -> Arc<Mutex<()>> {
        self.turn_locks.lock().await.entry(thread_id).or_default().clone()
    }

    pub async fn send(&self, thread_id: ThreadId, input: TurnInput) -> Result<TurnId> {
        let lock = self.turn_lock(thread_id).await;
        let _guard = lock.lock().await;
        self.send_inner(thread_id, input, None).await
    }

    async fn send_inner(&self, thread_id: ThreadId, mut input: TurnInput, command_id: Option<&str>) -> Result<TurnId> {
        if input.model.is_none() || input.effort.is_none() || input.permission_mode.is_none() {
            let info = self
                .readers
                .execute(move |conn| Ok(regia_storage::ReadStore::new(conn).thread(thread_id)?))
                .await?
                .ok_or(regia_storage::StorageError::ThreadNotFound(thread_id))?;
            if input.model.is_none() {
                input.model = info.model;
            }
            if input.effort.is_none() {
                input.effort = info.effort;
            }
            if input.permission_mode.is_none() {
                input.permission_mode = info.permission_mode;
            }
        }
        let selected_model = input.model.clone();
        let selected_effort = input.effort.clone();
        let selected_permission_mode = input.permission_mode.clone();
        self.ensure_session(
            thread_id,
            Some((
                selected_model.clone(),
                selected_effort.clone(),
                selected_permission_mode.clone(),
            )),
        )
        .await?;
        let setup = self.setup.read().await;
        if self.stopping.load(std::sync::atomic::Ordering::Acquire) {
            return Err(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::ShuttingDown).into());
        }
        let (session, barrier, forward_barrier, observed, event_gate, mut overflow, accepting, invalid) = {
            let sessions = self.sessions.lock().await;
            let managed = sessions.get(&thread_id).ok_or_else(|| anyhow!("session not active"))?;
            if managed.provider == regia_providers::claude::PROVIDER_ID {
                input.model = None;
                input.effort = None;
            }
            (
                managed.session.clone(),
                managed.barrier.clone(),
                managed.forward_barrier.clone(),
                managed.observed.clone(),
                managed.event_gate.clone(),
                managed.overflow.clone(),
                managed.accepting.clone(),
                managed.invalid.clone(),
            )
        };
        drop(setup);
        // Flush both stages before reserving the gate, so an already queued
        // terminal event cannot make an idle provider appear busy in storage.
        let (forwarded, flushed) = oneshot::channel();
        if forward_barrier.send(forwarded).is_ok() {
            let _ = flushed.await;
        }
        let (response, received) = oneshot::channel();
        if barrier.send(response).is_ok() {
            let _ = received.await;
        }
        let gate = event_gate.lock().await;
        if invalid.load(std::sync::atomic::Ordering::Acquire) {
            return Err(ProviderError::unavailable("event stream overflowed").into());
        }
        if self
            .store
            .execute(move |store| store.running_turn(thread_id))
            .await?
            .is_some()
        {
            return Err(regia_storage::StorageError::TurnInProgress(thread_id).into());
        }
        let turn_id = TurnId::new();
        let text = input.text.clone();
        observed.lock().unwrap().insert(turn_id, false);
        *accepting.lock().unwrap() = Some(turn_id);
        let _observation = TurnObservation {
            turns: observed.clone(),
            turn: turn_id,
        };
        let mut stop = self.stop_signal.subscribe();
        let mut overflowed = false;
        let send = session.send(turn_id, input);
        tokio::pin!(send);
        let first = tokio::select! {
            biased;
            _ = overflow.wait_for(|value| *value == Some(turn_id)) => { overflowed = true; Some(None) },
            result = &mut send => Some(Some(result)),
            _ = stop.wait_for(|stopping| *stopping) => None,
        };
        let result = if let Some(result) = first {
            result
        } else {
            tokio::select! {
                biased;
                _ = overflow.wait_for(|value| *value == Some(turn_id)) => { overflowed = true; None },
                result = &mut send => Some(result),
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => None,
            }
        };
        if let Some(Err(error)) = &result
            && provider_rejected_send(error)
        {
            *accepting.lock().unwrap() = None;
            return Err(error.clone().into());
        }
        let (forwarded, flushed) = oneshot::channel();
        if forward_barrier.send(forwarded).is_ok() {
            let _ = flushed.await;
        }
        let accepted = observed.lock().unwrap().get(&turn_id).copied().unwrap_or(false);
        if result.is_none() && !overflowed && !accepted {
            *accepting.lock().unwrap() = None;
            return Err(CommandOutcomeUnknown {
                command_id: command_id.unwrap_or("untracked").to_owned(),
            }
            .into());
        }
        let known = if overflowed || (result.is_none() && accepted) || result.as_ref().is_some_and(Result::is_ok) {
            command_id.map(|id| (id.to_owned(), serde_json::json!({"turn_id": turn_id, "steered": false})))
        } else {
            None
        };
        let known_commands = self.known_commands.clone();
        self.store
            .submit(move |store, events| {
                let now = now_ms();
                let batch = store.start_turn_with_events(
                    thread_id,
                    turn_id,
                    now,
                    vec![
                        NewEvent::new(thread_id, Some(turn_id), now, EventPayload::UserMessage { text }),
                        NewEvent::new(thread_id, Some(turn_id), now, EventPayload::TurnStarted),
                    ],
                )?;
                store.set_thread_agent_options(thread_id, selected_model.as_deref(), selected_effort.as_deref())?;
                store.set_thread_permission_mode(thread_id, selected_permission_mode.as_deref())?;
                if let Some((id, value)) = known {
                    known_commands.lock().unwrap().insert(id, ("thread.send", value));
                }
                for event in batch {
                    let _ = events.send(event);
                }
                Ok(())
            })
            .await?;
        {
            let mut active = accepting.lock().unwrap();
            overflowed |= *overflow.borrow() == Some(turn_id);
            *active = None;
        }
        if overflowed {
            self.store
                .submit(move |store, events| {
                    for event in store.fail_turn_with_error(thread_id, turn_id, now_ms(), "event_buffer_overflow")? {
                        let _ = events.send(event);
                    }
                    Ok(())
                })
                .await?;
            let session = session.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.force_terminate()).await;
            });
        }
        drop(gate);
        if overflowed {
            return Ok(turn_id);
        }
        if let Some(Err(error)) = result {
            // The forwarding task records ownership as soon as it receives an
            // event. The barrier above already flushed the provider snapshot,
            // so waiting for storage to drain the same events is unnecessary
            // when ownership is known and can starve this return under load.
            if observed.lock().unwrap().get(&turn_id).copied().unwrap_or(false) {
                return Err(error.into());
            }
            let (forwarded, flushed) = oneshot::channel();
            if forward_barrier.send(forwarded).is_ok() {
                let _ = flushed.await;
            }
            let (response, received) = oneshot::channel();
            if barrier.send(response).is_ok() {
                let _ = received.await;
            }
            if *overflow.borrow() == Some(turn_id) {
                let _gate = event_gate.lock().await;
                let running = self.store.execute(move |store| store.running_turn(thread_id)).await?;
                if running.is_some_and(|active| active.turn_id == turn_id) {
                    self.store
                        .submit(move |store, events| {
                            for event in
                                store.fail_turn_with_error(thread_id, turn_id, now_ms(), "event_buffer_overflow")?
                            {
                                let _ = events.send(event);
                            }
                            Ok(())
                        })
                        .await?;
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.force_terminate()).await;
                }
                return Ok(turn_id);
            }
            let accepted = observed.lock().unwrap().get(&turn_id).copied().unwrap_or(false);
            if accepted {
                return Err(error.into());
            }
            self.store
                .submit(move |store, events| {
                    let event = store.append_provider_event(
                        "",
                        NewEvent::new(
                            thread_id,
                            Some(turn_id),
                            now_ms(),
                            EventPayload::TurnEnd {
                                outcome: TurnOutcome::Failed,
                                reason: Some("provider_send_failed".into()),
                            },
                        ),
                        None,
                    )?;
                    let _ = events.send(event);
                    Ok(())
                })
                .await?;
            return Err(error.into());
        }
        Ok(turn_id)
    }

    pub async fn cancel(&self, thread_id: ThreadId) -> Result<()> {
        let session = self
            .sessions
            .lock()
            .await
            .get(&thread_id)
            .map(|managed| managed.session.clone());
        if let Some(session) = session {
            session.cancel().await?;
        } else {
            let exists = self
                .store
                .execute(move |store| store.thread(thread_id))
                .await?
                .is_some();
            if !exists {
                return Err(regia_storage::StorageError::ThreadNotFound(thread_id).into());
            }
            return Err(ProviderError::NoActiveTurn.into());
        }
        Ok(())
    }

    pub async fn respond_permission(
        &self,
        thread_id: ThreadId,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<()> {
        let session = self
            .sessions
            .lock()
            .await
            .get(&thread_id)
            .ok_or_else(|| anyhow!("session not active"))?
            .session
            .clone();
        if self
            .store
            .execute(move |s| s.permission_decision(request_id))
            .await?
            .is_some()
        {
            return Err(ProviderError::AlreadyDecided { request_id }.into());
        }
        session.respond_permission(request_id, decision).await?;
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.stopping.store(true, std::sync::atomic::Ordering::Release);
        self.stop_signal.send_replace(true);
        let _setup = tokio::time::timeout(std::time::Duration::from_secs(5), self.setup.write())
            .await
            .context("timed out waiting for session setup to stop")?;
        // In-flight sends need to acquire the setup read lock to observe stopping.
        drop(_setup);
        // Let in-flight sends receive their provider reply before closing sessions.
        // New sends observe the stopping flag before accessing a session.
        let locks: Vec<_> = self.turn_locks.lock().await.values().cloned().collect();
        let mut turn_guards = Vec::new();
        for lock in locks {
            let guard = tokio::time::timeout(std::time::Duration::from_secs(6), lock.lock_owned())
                .await
                .context("timed out waiting for in-flight send")?;
            turn_guards.push(guard);
        }
        let mut sessions = tokio::time::timeout(std::time::Duration::from_secs(5), self.sessions.lock())
            .await
            .context("timed out waiting for session operations to stop")?;
        let mut tasks = tokio::task::JoinSet::new();
        for managed in sessions.values() {
            managed.shutting_down.store(true, std::sync::atomic::Ordering::Release);
        }
        for (_, managed) in sessions.drain() {
            managed.shutting_down.store(true, std::sync::atomic::Ordering::Release);
            tasks.spawn(async move {
                let session = managed.session;
                let mut task = managed.task;
                let graceful = session.clone();
                let mut cleanup = tokio::spawn(async move {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), graceful.cancel()).await;
                    graceful.close().await
                });
                let finished = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    (&mut cleanup).await??;
                    (&mut task).await?;
                    Ok::<(), anyhow::Error>(())
                })
                .await;
                if matches!(finished, Ok(Ok(()))) {
                    return true;
                }
                tracing::warn!("provider shutdown did not finish, forcing termination");
                let forced = tokio::time::timeout(std::time::Duration::from_secs(5), session.force_terminate()).await;
                if !matches!(forced, Ok(Ok(()))) {
                    tracing::error!("provider force termination failed or timed out");
                }
                cleanup.abort();
                if !task.is_finished()
                    && tokio::time::timeout(std::time::Duration::from_secs(1), &mut task)
                        .await
                        .is_err()
                {
                    task.abort();
                }
                matches!(forced, Ok(Ok(())))
            });
        }
        drop(sessions);
        let mut all_stopped = true;
        while let Some(task) = tasks.join_next().await {
            all_stopped &= task?;
        }
        for provider in self.providers.values() {
            let provider = provider.clone();
            tasks.spawn(async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), provider.shutdown())
                    .await
                    .is_ok()
            });
        }
        while let Some(task) = tasks.join_next().await {
            all_stopped &= task?;
        }
        self.store
            .submit(|store, events| {
                let report = store.recover_interrupted(now_ms(), "daemon_shutdown")?;
                for event in report.events {
                    let _ = events.send(event);
                }
                Ok(())
            })
            .await?;
        if !all_stopped {
            return Err(anyhow!("one or more provider sessions did not stop cleanly"));
        }
        Ok(())
    }

    /// Persist outcomes already established by in-flight commands after shutdown.
    pub async fn finalize_shutdown_commands(&self) -> Result<()> {
        self.store.execute(|_| Ok(())).await?;
        let known = self.known_commands.lock().unwrap().clone();
        for (id, (method, value)) in known {
            self.store
                .execute(move |store| complete_known_command(store, &id, method, &value))
                .await?;
        }
        Ok(())
    }
}

impl Core {
    /// Probe registered providers without holding a storage connection.
    pub async fn provider_list(&self) -> Vec<regia_protocol::methods::ProviderInfo> {
        let mut providers = Vec::new();
        for adapter in self.providers.values() {
            let probe = adapter.probe().await;
            providers.push(regia_protocol::methods::ProviderInfo {
                permission_modes: match adapter.id() {
                    "claude-code" => [
                        "default",
                        "manual",
                        "acceptEdits",
                        "auto",
                        "dontAsk",
                        "plan",
                        "bypassPermissions",
                    ]
                    .as_slice(),
                    "codex" => ["default", "read-only", "ask", "auto-edit", "full-access"].as_slice(),
                    _ => &[],
                }
                .iter()
                .map(|id| regia_protocol::methods::ProviderPermissionMode {
                    id: (*id).into(),
                    is_default: *id == "default",
                    dangerous: matches!(*id, "bypassPermissions" | "full-access"),
                })
                .collect(),
                models: if probe.is_ok() {
                    adapter.models().await
                } else {
                    Vec::new()
                },
                id: adapter.id().to_owned(),
                available: probe.is_ok(),
                version: probe.as_ref().ok().cloned().flatten(),
                capabilities: adapter.capabilities().to_strings(),
                unavailable_reason: probe.err().map(|e| e.to_string()),
            });
        }
        providers.sort_by(|a, b| a.id.cmp(&b.id));
        providers
    }

    async fn previous_command<T: serde::de::DeserializeOwned>(&self, id: &str, method: &str) -> Result<Option<T>> {
        let owned_id = id.to_owned();
        let key = owned_id.clone();
        let method = method.to_owned();
        match self
            .store
            .execute(move |store| store.reserve_command(&key, &method, now_ms()))
            .await?
        {
            regia_storage::CommandReservation::Reserved => Ok(None),
            regia_storage::CommandReservation::Pending => Err(CommandOutcomeUnknown { command_id: owned_id }.into()),
            regia_storage::CommandReservation::Completed(value) => {
                if let Some(error) = value.get("__regia_command_error") {
                    return Err(serde_json::from_value::<regia_protocol::ProtocolError>(error.clone())?.into());
                }
                Ok(Some(serde_json::from_value(value)?))
            }
        }
    }

    async fn save_command_error(
        &self,
        id: &str,
        method: &'static str,
        error: regia_protocol::ProtocolError,
    ) -> Result<()> {
        let id = id.to_owned();
        let value = serde_json::json!({"__regia_command_error": error});
        self.known_commands
            .lock()
            .unwrap()
            .insert(id.clone(), (method, value.clone()));
        let key = id.clone();
        self.store
            .execute(move |store| complete_known_command(store, &id, method, &value))
            .await?;
        self.known_commands.lock().unwrap().remove(&key);
        Ok(())
    }

    async fn save_command<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        id: String,
        method: &'static str,
        result: &T,
    ) -> Result<T> {
        let value = serde_json::to_value(result)?;
        self.known_commands
            .lock()
            .unwrap()
            .insert(id.clone(), (method, value.clone()));
        let key = id.clone();
        let saved = self
            .store
            .execute(move |store| complete_known_command(store, &id, method, &value))
            .await?;
        self.known_commands.lock().unwrap().remove(&key);
        Ok(serde_json::from_value(saved)?)
    }

    async fn save_known_error(&self, id: &str, method: &'static str, error: &anyhow::Error) -> Result<()> {
        let protocol = if let Some(error) = error.downcast_ref::<regia_protocol::ProtocolError>() {
            Some(error.clone())
        } else if let Some(error) = error.downcast_ref::<ProviderError>() {
            Some(error.clone().into())
        } else {
            match error.downcast_ref::<regia_storage::StorageError>() {
                Some(regia_storage::StorageError::ThreadNotFound(thread)) => {
                    Some(regia_protocol::ProtocolError::not_found("thread", thread))
                }
                Some(regia_storage::StorageError::TurnInProgress(thread)) => Some(
                    regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::TurnInProgress)
                        .param("thread_id", thread.to_string()),
                ),
                _ => None,
            }
        };
        if let Some(protocol) = protocol {
            self.save_command_error(id, method, protocol).await?;
        }
        Ok(())
    }

    pub async fn create_command(
        &self,
        params: regia_protocol::methods::ThreadCreateParams,
    ) -> Result<regia_protocol::methods::ThreadCreateResult> {
        let id = params.command_id.to_string();
        let command = self.command_lock(&id).await;
        let _guard = command.lock().await;
        let thread_id = ThreadId::new();
        let key = id.clone();
        match self
            .store
            .execute(move |store| store.reserve_create(&key, thread_id, now_ms()))
            .await?
        {
            regia_storage::CommandReservation::Reserved => {}
            regia_storage::CommandReservation::Pending => return Err(CommandOutcomeUnknown { command_id: id }.into()),
            regia_storage::CommandReservation::Completed(value) => {
                if let Some(error) = value.get("__regia_command_error") {
                    return Err(serde_json::from_value::<regia_protocol::ProtocolError>(error.clone())?.into());
                }
                return Ok(serde_json::from_value(value)?);
            }
        }
        if !std::path::Path::new(&params.cwd).is_dir() {
            let error = regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::WorkspaceNotFound)
                .param("path", params.cwd.clone());
            self.save_command_error(&id, "thread.create", error.clone()).await?;
            return Err(error.into());
        }
        if !self.providers.contains_key(&params.provider) {
            let error: regia_protocol::ProtocolError = ProviderError::Unavailable {
                detail: format!("unknown provider: {}", params.provider),
            }
            .into();
            self.save_command_error(&id, "thread.create", error.clone()).await?;
            return Err(error.into());
        }
        let thread = match self
            .create_thread_inner(
                &params.provider,
                params.cwd.into(),
                params.title,
                Some((id.clone(), thread_id)),
                (params.model, params.effort, params.permission_mode),
            )
            .await
        {
            Ok(thread) => thread,
            Err(error) => {
                self.save_known_error(&id, "thread.create", &error).await?;
                return Err(error);
            }
        };
        Ok(regia_protocol::methods::ThreadCreateResult { thread })
    }

    pub async fn send_command(
        &self,
        params: regia_protocol::methods::ThreadSendParams,
    ) -> Result<regia_protocol::methods::ThreadSendResult> {
        let id = params.command_id.to_string();
        let command = self.command_lock(&id).await;
        let _guard = command.lock().await;
        if let Some(result) = self.previous_command(&id, "thread.send").await? {
            return Ok(result);
        }
        let thread_id = params.thread_id;
        if params.permission_mode.is_some() {
            let info = self
                .readers
                .execute(move |conn| Ok(regia_storage::ReadStore::new(conn).thread(thread_id)?))
                .await?;
            let validation = match info {
                Some(info) => validate_permission_mode(&info.provider, params.permission_mode.as_deref()),
                None => Err(regia_storage::StorageError::ThreadNotFound(thread_id).into()),
            };
            if let Err(error) = validation {
                self.save_known_error(&id, "thread.send", &error).await?;
                return Err(error);
            }
        }
        let thread_lock = self.turn_lock(thread_id).await;
        let _thread_guard = thread_lock.lock().await;
        let running = self.store.execute(move |store| store.running_turn(thread_id)).await?;
        if let Some(turn) = running {
            let session = self
                .sessions
                .lock()
                .await
                .get(&thread_id)
                .map(|managed| managed.session.clone());
            if let Some(session) = session
                && session.supports(regia_providers::Capability::Steering)
            {
                if let Err(error) = session.steer(turn.turn_id, TurnInput::new(params.text.clone())).await {
                    if provider_rejected_send(&error) {
                        self.save_known_error(&id, "thread.send", &anyhow::Error::from(error.clone()))
                            .await?;
                    }
                    return Err(error.into());
                }
                let next_mode = params.permission_mode.clone();
                if next_mode.is_some() {
                    self.store
                        .execute(move |store| store.set_thread_permission_mode(thread_id, next_mode.as_deref()))
                        .await?;
                }
                self.store
                    .append(vec![NewEvent::new(
                        thread_id,
                        Some(turn.turn_id),
                        now_ms(),
                        EventPayload::UserMessage { text: params.text },
                    )])
                    .await?;
                let result = regia_protocol::methods::ThreadSendResult {
                    turn_id: turn.turn_id,
                    steered: true,
                };
                return self.save_command(id, "thread.send", &result).await;
            }
        }
        if let Err(error) = self.ensure_session(params.thread_id, None).await {
            if error.downcast_ref::<regia_protocol::ProtocolError>().is_some()
                || error.downcast_ref::<ProviderError>().is_some_and(|error| {
                    provider_rejected_send(error) || matches!(error, ProviderError::Unavailable { .. })
                })
                || matches!(
                    error.downcast_ref::<regia_storage::StorageError>(),
                    Some(regia_storage::StorageError::ThreadNotFound(_))
                )
            {
                self.save_known_error(&id, "thread.send", &error).await?;
            }
            return Err(error);
        }
        let turn_id = match self
            .send_inner(
                params.thread_id,
                TurnInput {
                    text: params.text,
                    model: params.model,
                    effort: params.effort,
                    permission_mode: params.permission_mode,
                },
                Some(&id),
            )
            .await
        {
            Ok(turn_id) => turn_id,
            Err(error) => {
                if error.downcast_ref::<regia_protocol::ProtocolError>().is_some()
                    || matches!(
                        error.downcast_ref::<regia_storage::StorageError>(),
                        Some(
                            regia_storage::StorageError::ThreadNotFound(_)
                                | regia_storage::StorageError::TurnInProgress(_)
                        )
                    )
                    || error
                        .downcast_ref::<ProviderError>()
                        .is_some_and(provider_rejected_send)
                {
                    self.save_known_error(&id, "thread.send", &error).await?;
                }
                return Err(error);
            }
        };
        let result = regia_protocol::methods::ThreadSendResult {
            turn_id,
            steered: false,
        };
        self.save_command(id, "thread.send", &result).await
    }

    pub async fn cancel_command(
        &self,
        params: regia_protocol::methods::TurnCancelParams,
    ) -> Result<regia_protocol::methods::TurnCancelResult> {
        let id = params.command_id.to_string();
        let command = self.command_lock(&id).await;
        let _guard = command.lock().await;
        if let Some(result) = self.previous_command(&id, "turn.cancel").await? {
            return Ok(result);
        }
        let thread = params.thread_id;
        let turn_id = self
            .store
            .execute(move |store| store.running_turn(thread))
            .await?
            .map(|turn| turn.turn_id);
        let cancellation = if let Some(expected) = params.expected_turn_id {
            let session = self
                .sessions
                .lock()
                .await
                .get(&thread)
                .map(|managed| managed.session.clone());
            match session {
                Some(session) => session.cancel_turn(expected).await.map_err(anyhow::Error::from),
                None => Err(ProviderError::TurnNotRunning { turn_id: expected }.into()),
            }
        } else {
            self.cancel(thread).await
        };
        if let Err(error) = cancellation {
            if matches!(
                error.downcast_ref::<ProviderError>(),
                Some(
                    ProviderError::NoActiveTurn
                        | ProviderError::TurnNotRunning { .. }
                        | ProviderError::CancelNotRegistered { .. }
                )
            ) || matches!(
                error.downcast_ref::<regia_storage::StorageError>(),
                Some(regia_storage::StorageError::ThreadNotFound(_))
            ) {
                self.save_known_error(&id, "turn.cancel", &error).await?;
            }
            return Err(error);
        }
        let result = regia_protocol::methods::TurnCancelResult {
            cancelled: true,
            turn_id: params.expected_turn_id.or(turn_id),
        };
        self.save_command(id, "turn.cancel", &result).await
    }

    pub async fn permission_command(
        &self,
        params: regia_protocol::methods::PermissionRespondParams,
    ) -> Result<regia_protocol::methods::PermissionRespondResult> {
        use rusqlite::OptionalExtension;
        let id = params.command_id.to_string();
        let command = self.command_lock(&id).await;
        let _guard = command.lock().await;
        if let Some(result) = self.previous_command(&id, "permission.respond").await? {
            return Ok(result);
        }
        let request_id = params.request_id;
        let thread = self
            .readers
            .execute(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT thread_id FROM permission_requests WHERE request_id = ?1",
                        [request_id.to_string()],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?)
            })
            .await?;
        if let Some(expected) = params.thread_id
            && thread.as_deref() != Some(expected.to_string().as_str())
        {
            let error: anyhow::Error =
                regia_protocol::ProtocolError::not_found("permission_request", request_id).into();
            self.save_known_error(&id, "permission.respond", &error).await?;
            return Err(error);
        }
        let sessions = self.sessions.lock().await;
        let thread_id = sessions.keys().find(|tid| Some(tid.to_string()) == thread).copied();
        drop(sessions);
        let Some(thread_id) = thread_id else {
            let error: anyhow::Error = ProviderError::AlreadyDecided { request_id }.into();
            self.save_known_error(&id, "permission.respond", &error).await?;
            return Err(error);
        };
        if let Err(error) = self.respond_permission(thread_id, request_id, params.decision).await {
            if matches!(
                error.downcast_ref::<ProviderError>(),
                Some(
                    ProviderError::AlreadyDecided { .. }
                        | ProviderError::Unsupported { .. }
                        | ProviderError::UnsupportedWithReason { .. }
                )
            ) {
                self.save_known_error(&id, "permission.respond", &error).await?;
            }
            return Err(error);
        }
        let result = regia_protocol::methods::PermissionRespondResult {
            request_id,
            decision: params.decision,
        };
        self.save_command(id, "permission.respond", &result).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_providers::fake::FakeAdapter;

    #[test]
    fn send_rejection_distinguishes_unsupported_from_unknown_outcomes() {
        let turn = TurnId::new();
        let rejected = [
            ProviderError::Unsupported {
                capability: regia_providers::Capability::Steering,
            },
            ProviderError::UnsupportedWithReason {
                capability: regia_providers::Capability::Steering,
                reason: "shape".into(),
            },
            ProviderError::TurnInProgress { turn_id: turn },
            ProviderError::NoActiveTurn,
            ProviderError::TurnMismatch {
                expected: turn,
                active: TurnId::new(),
            },
            ProviderError::TurnNotRunning { turn_id: turn },
            ProviderError::AlreadyDecided {
                request_id: PermissionRequestId::new(),
            },
            ProviderError::UnknownSession {
                native_session_id: "session".into(),
            },
            ProviderError::SessionBusy {
                native_session_id: "session".into(),
            },
        ];
        for error in rejected {
            assert!(provider_rejected_send(&error), "{error:?}");
        }
        for error in [
            ProviderError::unavailable("connection lost"),
            ProviderError::internal("unknown"),
            ProviderError::Crashed { detail: None },
        ] {
            assert!(!provider_rejected_send(&error), "{error:?}");
        }
    }

    #[derive(Debug)]
    struct RejectCancelDriver {
        _events: regia_providers::EventChannel,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl regia_providers::SessionDriver for RejectCancelDriver {
        fn capabilities(&self) -> regia_providers::Capabilities {
            regia_providers::Capabilities::new([regia_providers::Capability::Cancel])
        }
        fn native_session_id(&self) -> Option<regia_protocol::ids::NativeSessionId> {
            None
        }
        async fn send(&self, _: TurnId, _: TurnInput) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
        async fn cancel(&self, _: Option<TurnId>) -> std::result::Result<(), ProviderError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ProviderError::CancelNotRegistered {
                detail: "provider stopped".into(),
            })
        }
        async fn respond_permission(
            &self,
            _: PermissionRequestId,
            _: PermissionDecision,
        ) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancellation_rejected_before_registration_is_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
            .await
            .unwrap();
        let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        let (events, stream) = regia_providers::EventChannel::pair();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let driver = Arc::new(RejectCancelDriver {
            _events: events,
            calls: calls.clone(),
        });
        core.install_session(
            thread.thread_id,
            "fake".into(),
            Session::new(driver, stream, dir.path().to_owned()),
        )
        .await
        .unwrap();
        let params = regia_protocol::methods::TurnCancelParams {
            command_id: regia_protocol::ids::CommandId::new(),
            thread_id: thread.thread_id,
            expected_turn_id: Some(TurnId::new()),
        };
        let first = core.cancel_command(params.clone()).await.unwrap_err();
        let first: regia_protocol::ProtocolError = first.downcast_ref::<ProviderError>().unwrap().clone().into();
        let second = core.cancel_command(params).await.unwrap_err();
        assert_eq!(second.downcast_ref::<regia_protocol::ProtocolError>().unwrap(), &first);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        core.shutdown().await.unwrap();
    }

    #[derive(Debug)]
    struct FloodDriver {
        events: regia_providers::EventChannel,
        stop: Arc<std::sync::atomic::AtomicBool>,
        single: bool,
        hold: bool,
    }

    #[async_trait::async_trait]
    impl regia_providers::SessionDriver for FloodDriver {
        fn capabilities(&self) -> regia_providers::Capabilities {
            regia_providers::Capabilities::default()
        }

        fn native_session_id(&self) -> Option<regia_protocol::ids::NativeSessionId> {
            None
        }

        async fn send(&self, turn: TurnId, _: TurnInput) -> std::result::Result<(), ProviderError> {
            let event = move || {
                regia_providers::AdapterEvent::for_turn(
                    turn,
                    EventPayload::Error {
                        code: "test".into(),
                        detail: None,
                    },
                    None,
                )
            };
            assert!(self.events.send(event()));
            if self.single {
                return Err(ProviderError::internal("after event"));
            }
            let events = self.events.clone();
            let stop = self.stop.clone();
            let flood_until_overflow = self.hold;
            let (started, ready) = oneshot::channel();
            tokio::spawn(async move {
                assert!(events.send(event()));
                let _ = started.send(());
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    if !events.send(event()) {
                        break;
                    }
                    if flood_until_overflow {
                        tokio::task::yield_now().await;
                    } else {
                        // Keep producing while the send completes, without
                        // turning this ownership test into an overflow test.
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
            });
            ready.await.unwrap();
            if self.hold {
                std::future::pending::<()>().await;
            }
            Err(ProviderError::internal("after event"))
        }

        async fn cancel(&self, _: Option<TurnId>) -> std::result::Result<(), ProviderError> {
            Ok(())
        }

        async fn respond_permission(
            &self,
            _: PermissionRequestId,
            _: PermissionDecision,
        ) -> std::result::Result<(), ProviderError> {
            Ok(())
        }

        async fn close(&self) -> std::result::Result<(), ProviderError> {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }
    }

    #[derive(Debug)]
    struct PendingDriver {
        events: std::sync::Mutex<Option<regia_providers::EventChannel>>,
        started: tokio::sync::Notify,
        emit: bool,
    }

    #[async_trait::async_trait]
    impl regia_providers::SessionDriver for PendingDriver {
        fn capabilities(&self) -> regia_providers::Capabilities {
            Default::default()
        }
        fn native_session_id(&self) -> Option<regia_protocol::ids::NativeSessionId> {
            None
        }
        async fn send(&self, turn: TurnId, _: TurnInput) -> std::result::Result<(), ProviderError> {
            if self.emit {
                assert!(
                    self.events
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .send(regia_providers::AdapterEvent::for_turn(
                            turn,
                            EventPayload::Error {
                                code: "accepted".into(),
                                detail: None,
                            },
                            None
                        ),)
                );
            }
            self.started.notify_one();
            std::future::pending().await
        }
        async fn cancel(&self, _: Option<TurnId>) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_permission(
            &self,
            _: PermissionRequestId,
            _: PermissionDecision,
        ) -> std::result::Result<(), ProviderError> {
            Ok(())
        }
        async fn close(&self) -> std::result::Result<(), ProviderError> {
            self.events.lock().unwrap().take();
            Ok(())
        }
    }

    async fn shutdown_pending_send(emit: bool) {
        use regia_protocol::ids::CommandId;
        use regia_protocol::methods::ThreadSendParams;
        let dir = tempfile::tempdir().unwrap();
        let core = Arc::new(
            Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
                .await
                .unwrap(),
        );
        let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        let (events, stream) = regia_providers::EventChannel::pair();
        let driver = Arc::new(PendingDriver {
            events: std::sync::Mutex::new(Some(events)),
            started: tokio::sync::Notify::new(),
            emit,
        });
        core.install_session(
            thread.thread_id,
            "fake".into(),
            Session::new(driver.clone(), stream, dir.path().to_owned()),
        )
        .await
        .unwrap();
        let params = ThreadSendParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: CommandId::new(),
            thread_id: thread.thread_id,
            text: "hello".into(),
        };
        let sending_core = core.clone();
        let sending_params = params.clone();
        let send = tokio::spawn(async move { sending_core.send_command(sending_params).await });
        driver.started.notified().await;
        let shutdown_core = core.clone();
        let shutdown = tokio::spawn(async move { shutdown_core.shutdown().await });
        let result = send.await.unwrap();
        shutdown.await.unwrap().unwrap();
        if emit {
            let result = result.unwrap();
            assert_eq!(core.send_command(params).await.unwrap(), result);
            let events = core.store.execute(|store| store.events_after(0, 100)).await.unwrap();
            assert!(events.iter().any(|event| event.turn_id == Some(result.turn_id)
                && matches!(
                    &event.event.payload,
                    EventPayload::TurnEnd {
                        outcome: TurnOutcome::Interrupted,
                        ..
                    }
                )));
        } else {
            assert!(result.unwrap_err().downcast_ref::<CommandOutcomeUnknown>().is_some());
            assert!(
                core.send_command(params)
                    .await
                    .unwrap_err()
                    .downcast_ref::<CommandOutcomeUnknown>()
                    .is_some()
            );
            let events = core.store.execute(|store| store.events_after(0, 100)).await.unwrap();
            assert!(!events.iter().any(|event| event.turn_id.is_some()));
        }
    }

    #[tokio::test]
    async fn invalid_session_resume_error_is_replayed() {
        use regia_protocol::ids::{CommandId, NativeSessionId};
        use regia_protocol::methods::ThreadSendParams;
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
            .await
            .unwrap();
        let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        core.sessions
            .lock()
            .await
            .get(&thread.thread_id)
            .unwrap()
            .invalid
            .store(true, std::sync::atomic::Ordering::Release);
        core.store
            .execute(move |store| {
                store.set_native_session(thread.thread_id, "fake", &NativeSessionId("missing".into()), now_ms())
            })
            .await
            .unwrap();
        let params = ThreadSendParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: CommandId::new(),
            thread_id: thread.thread_id,
            text: "retry".into(),
        };
        let first = core.send_command(params.clone()).await.unwrap_err();
        let replay = core.send_command(params).await.unwrap_err();
        let first = first.downcast::<regia_protocol::ProtocolError>().unwrap();
        let replay = replay.downcast::<regia_protocol::ProtocolError>().unwrap();
        assert_eq!(first.kind, regia_protocol::ErrorKind::ProviderUnavailable);
        assert_eq!(first.params["reason"], "native_session_unknown");
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(replay).unwrap()
        );
    }

    #[tokio::test]
    async fn shutdown_pending_send_with_event_is_accepted_and_interrupted() {
        shutdown_pending_send(true).await;
    }

    #[tokio::test]
    async fn shutdown_pending_send_without_evidence_remains_unknown() {
        shutdown_pending_send(false).await;
    }

    #[tokio::test]
    async fn shutdown_finalizer_persists_known_and_leaves_unknown_pending() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(dir.path().join("db"), vec![]).await.unwrap();
        core.store
            .execute(|store| {
                store.reserve_command("known", "thread.send", now_ms())?;
                store.reserve_command("unknown", "thread.send", now_ms())?;
                Ok(())
            })
            .await
            .unwrap();
        let expected = regia_protocol::methods::ThreadSendResult {
            turn_id: TurnId::new(),
            steered: false,
        };
        core.known_commands.lock().unwrap().insert(
            "known".into(),
            ("thread.send", serde_json::to_value(&expected).unwrap()),
        );
        core.finalize_shutdown_commands().await.unwrap();
        core.finalize_shutdown_commands().await.unwrap();
        assert_eq!(
            core.previous_command::<regia_protocol::methods::ThreadSendResult>("known", "thread.send")
                .await
                .unwrap(),
            Some(expected)
        );
        assert!(
            core.previous_command::<regia_protocol::methods::ThreadSendResult>("unknown", "thread.send")
                .await
                .unwrap_err()
                .downcast_ref::<CommandOutcomeUnknown>()
                .is_some()
        );
    }

    #[tokio::test]
    async fn overflowing_acceptance_fails_turn_and_other_thread_continues() {
        use regia_protocol::ids::CommandId;
        use regia_protocol::methods::ThreadSendParams;
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open_with_event_buffer_limits(
            dir.path().join("db"),
            vec![Arc::new(FakeAdapter::new())],
            EventBufferLimits { items: 2, bytes: 512 },
        )
        .await
        .unwrap();
        let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        let other = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        let (events, stream) = regia_providers::EventChannel::pair();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let driver = FloodDriver {
            events,
            stop: stop.clone(),
            single: false,
            hold: true,
        };
        core.install_session(
            thread.thread_id,
            "fake".into(),
            Session::new(Arc::new(driver), stream, dir.path().to_owned()),
        )
        .await
        .unwrap();
        let params = ThreadSendParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: CommandId::new(),
            thread_id: thread.thread_id,
            text: "flood".into(),
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), core.send_command(params.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, core.send_command(params).await.unwrap());
        let all = core.store().execute(|store| store.events_after(0, 1000)).await.unwrap();
        let payloads: Vec<_> = all
            .iter()
            .filter(|event| event.turn_id == Some(result.turn_id))
            .map(|event| &event.event.payload)
            .collect();
        assert!(
            matches!(payloads.as_slice(), [EventPayload::UserMessage { .. }, EventPayload::TurnStarted, EventPayload::Error { code, .. }, EventPayload::TurnEnd { outcome: TurnOutcome::Failed, .. }] if code == "event_buffer_overflow")
        );
        assert!(core.send(other.thread_id, "normal".into()).await.is_ok());
        let retry = ThreadSendParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: CommandId::new(),
            thread_id: thread.thread_id,
            text: "after overflow".into(),
        };
        let recovered = core.send_command(retry.clone()).await.unwrap();
        assert_eq!(core.send_command(retry).await.unwrap(), recovered);
        stop.store(true, std::sync::atomic::Ordering::Release);
    }

    #[tokio::test]
    async fn send_error_with_continuous_events_finishes_and_preserves_provider_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
            .await
            .unwrap();
        let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        let (events, stream) = regia_providers::EventChannel::pair();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let driver = FloodDriver {
            events,
            stop: stop.clone(),
            single: false,
            hold: false,
        };
        let session = Session::new(Arc::new(driver), stream, dir.path().to_owned());
        core.install_session(thread.thread_id, "fake".into(), session)
            .await
            .unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            core.send(thread.thread_id, "test".into()),
        )
        .await
        .expect("send error was starved by event stream")
        .unwrap_err();
        assert!(error.downcast_ref::<ProviderError>().is_some());
        stop.store(true, std::sync::atomic::Ordering::Release);
        let running = core
            .store
            .execute(move |store| store.running_turn(thread.thread_id))
            .await
            .unwrap();
        assert!(running.is_some(), "core incorrectly committed a failed terminal event");
        drop(core);
    }

    #[tokio::test]
    async fn send_error_after_single_queued_event_keeps_provider_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
            .await
            .unwrap();
        let thread = core.create_thread("fake", dir.path().to_owned(), None).await.unwrap();
        let (events, stream) = regia_providers::EventChannel::pair();
        let driver = FloodDriver {
            events,
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            single: true,
            hold: false,
        };
        core.install_session(
            thread.thread_id,
            "fake".into(),
            Session::new(Arc::new(driver), stream, dir.path().to_owned()),
        )
        .await
        .unwrap();
        assert!(core.send(thread.thread_id, "test".into()).await.is_err());
        let running = core
            .store
            .execute(move |store| store.running_turn(thread.thread_id))
            .await
            .unwrap();
        assert!(
            running.is_some(),
            "queued provider event must prevent a synthetic terminal"
        );
        drop(core);
    }

    #[tokio::test]
    async fn shutdown_reports_bounded_wait_when_session_setup_is_stuck() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(dir.path().join("db"), vec![Arc::new(FakeAdapter::new())])
            .await
            .unwrap();
        let guard = core.setup.write().await;
        let error = tokio::time::timeout(std::time::Duration::from_secs(7), core.shutdown())
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("session setup"));
        drop(guard);
        core.shutdown().await.unwrap();
    }
}

#[cfg(all(test, unix))]
mod title_generation_tests {
    use super::*;
    #[tokio::test]
    async fn script_naming_runs_once_and_respects_user_rename() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("namer");
        std::fs::write(&program, "#!/bin/sh\ncat >/dev/null\nprintf 'Generated title'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let thread_id = ThreadId::new();
        store
            .create_thread(&ThreadInfo {
                workspace_id: None,
                model: None,
                effort: None,
                permission_mode: None,
                thread_id,
                provider: "fake".into(),
                cwd: dir.path().to_string_lossy().into(),
                title: None,
                status: ThreadStatus::Idle,
                active_turn: None,
                created_ms: 1,
                last_activity_ms: 1,
                last_thread_seq: 0,
            })
            .unwrap();
        let turn_id = TurnId::new();
        store.start_turn(thread_id, turn_id, 2).unwrap();
        store
            .append(vec![
                NewEvent::new(
                    thread_id,
                    Some(turn_id),
                    2,
                    EventPayload::UserMessage {
                        text: "first question".into(),
                    },
                ),
                NewEvent::new(
                    thread_id,
                    Some(turn_id),
                    3,
                    EventPayload::TextDelta { text: "answer".into() },
                ),
            ])
            .unwrap();
        store.finish_turn(turn_id, TurnOutcome::Completed, None, 4).unwrap();
        let (user, reply) = store.claim_auto_title(thread_id, turn_id).unwrap().unwrap();
        let generated = generate_title_with_program(program.to_str().unwrap(), &user, &reply, turn_id).await;
        store
            .update_thread_command(
                regia_protocol::CommandId::new(),
                thread_id,
                Some("Manual title".into()),
                false,
                5,
            )
            .unwrap();
        assert!(store.apply_auto_title(thread_id, generated, 6).unwrap().is_none());
        assert!(store.claim_auto_title(thread_id, turn_id).unwrap().is_none());
        assert_eq!(
            store.thread(thread_id).unwrap().unwrap().title.as_deref(),
            Some("Manual title")
        );
    }

    #[tokio::test]
    async fn scripted_namer_and_fallback_are_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("namer");
        std::fs::write(
            &program,
            "#!/bin/sh\ncat >/dev/null\nprintf 'one two three four five six seven eight'\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let title = generate_title_with_program(program.to_str().unwrap(), "question", "reply", TurnId::new()).await;
        assert_eq!(title, "one two three four five six");
        let fallback = generate_title_with_program(
            "/missing-regia-title-program",
            "中文问题一二三四五六七八九十更多",
            "reply",
            TurnId::new(),
        )
        .await;
        assert!(fallback.chars().count() <= 16);
    }
}
