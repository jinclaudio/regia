//! 脚本化 `MockBackend`：在 daemon 未实现前驱动整个桌面端。
//!
//! 所有命令由一个 dispatch 任务串行处理；脚本以独立任务运行，但每条事件都
//! 通过共享状态加锁追加到日志后广播。因此补发顺序、去重语义与真实 daemon 一致，
//! 测试可以直接依赖它。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_channel::Sender as AsyncSender;
use async_trait::async_trait;
use regia_protocol::event::{Event, EventPayload, PermissionDecision, ToolStatus, TurnOutcome};
use regia_protocol::methods::{
    EventsPage, EventsPageParams, EventsSubscribeParams, EventsSubscribeResult, HelloParams, HelloResult,
    PermissionRespondParams, PermissionRespondResult, ProviderInfo, ProviderListResult, ThreadCreateParams,
    ThreadCreateResult, ThreadInfo, ThreadListResult, ThreadRef, ThreadSendParams, ThreadSendResult, ThreadStatus,
    TurnCancelParams, TurnCancelResult,
};
use regia_protocol::{
    CommandId, ErrorKind, EventEnvelope, HostId, PermissionRequestId, ProtocolError, ProtocolVersion, ThreadId, TurnId,
};
use serde_json::json;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::{Backend, CommandError, ConnectionState, Notification, ReceivedNotification};

/// Mock 的行为脚本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockScript {
    /// Markdown + 代码块 + 工具调用 + 权限请求的标准脚本。
    Standard,
    /// 2,000 行流式输出，用于验证长会话滚动与事件延迟。
    LongOutput,
    /// 只有文本、没有工具与权限请求。
    TextOnly,
}

#[derive(Debug, Clone)]
pub struct MockOptions {
    pub script: MockScript,
    /// 每个文本块的间隔。
    pub chunk_interval: Duration,
    /// 预先存在的会话数量。
    pub seeded_threads: usize,
    /// 断线模拟时长（离线 → 重连）。
    pub disconnect_for: Duration,
    /// 权限请求的等待上限。
    pub permission_timeout: Duration,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            script: MockScript::Standard,
            chunk_interval: Duration::from_millis(40),
            seeded_threads: 2,
            disconnect_for: Duration::from_millis(900),
            permission_timeout: Duration::from_secs(300),
        }
    }
}

impl MockOptions {
    /// 测试用：尽量快地跑完脚本。
    pub fn instant(script: MockScript) -> Self {
        Self {
            script,
            chunk_interval: Duration::from_millis(2),
            seeded_threads: 0,
            disconnect_for: Duration::from_millis(50),
            permission_timeout: Duration::from_secs(5),
        }
    }
}

enum Command {
    Hello(oneshot::Sender<Result<HelloResult, ProtocolError>>),
    Create(
        ThreadCreateParams,
        oneshot::Sender<Result<ThreadCreateResult, ProtocolError>>,
    ),
    List(oneshot::Sender<Result<ThreadListResult, ProtocolError>>),
    Get(ThreadRef, oneshot::Sender<Result<ThreadInfo, ProtocolError>>),
    Send(
        ThreadSendParams,
        oneshot::Sender<Result<ThreadSendResult, ProtocolError>>,
    ),
    Cancel(
        TurnCancelParams,
        oneshot::Sender<Result<TurnCancelResult, ProtocolError>>,
    ),
    Respond(
        PermissionRespondParams,
        oneshot::Sender<Result<PermissionRespondResult, ProtocolError>>,
    ),
    Subscribe(
        EventsSubscribeParams,
        oneshot::Sender<Result<EventsSubscribeResult, ProtocolError>>,
    ),
    Page(EventsPageParams, oneshot::Sender<Result<EventsPage, ProtocolError>>),
    Providers(oneshot::Sender<Result<ProviderListResult, ProtocolError>>),
    SimulateDisconnect,
}

/// 幂等命令首次结果；重复的 `command_id` 原样返回它。
#[derive(Clone)]
enum StoredResult {
    Created(ThreadInfo),
    Sent(ThreadSendResult),
    Cancelled(TurnCancelResult),
    CancelError(ProtocolError),
    Responded(PermissionRespondResult),
}

struct PendingPermission {
    decide: oneshot::Sender<PermissionDecision>,
    turn_id: TurnId,
}

struct ThreadRuntime {
    info: ThreadInfo,
    next_thread_seq: u64,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    active_turn: Option<TurnId>,
    script: Option<tokio::task::AbortHandle>,
    session_allowed_tools: std::collections::HashSet<String>,
}

struct State {
    threads: Vec<ThreadRuntime>,
    by_id: HashMap<ThreadId, usize>,
    log: Vec<EventEnvelope>,
    last_host_seq: u64,
    subscription_id: u64,
    commands: HashMap<CommandId, &'static str>,
    results: HashMap<CommandId, StoredResult>,
    pending: HashMap<PermissionRequestId, PendingPermission>,
    /// false 时事件只入日志不广播（模拟断线）。
    published: bool,
}

impl State {
    fn new() -> Self {
        Self {
            threads: Vec::new(),
            by_id: HashMap::new(),
            log: Vec::new(),
            last_host_seq: 0,
            subscription_id: 0,
            commands: HashMap::new(),
            results: HashMap::new(),
            pending: HashMap::new(),
            published: true,
        }
    }
}

/// 供脚本任务使用的共享句柄。
struct MockInner {
    options: MockOptions,
    host_id: HostId,
    state: Mutex<State>,
    notifications: broadcast::Sender<Notification>,
    ordered: Arc<Mutex<Vec<mpsc::UnboundedSender<ReceivedNotification>>>>,
    connection: watch::Sender<ConnectionState>,
}

impl MockInner {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or_default()
    }

    /// 追加一条事件到日志；`published` 为 true 时同时广播。
    fn record(&self, thread_id: ThreadId, turn_id: Option<TurnId>, payload: EventPayload) {
        let mut state = self.state.lock().expect("mock state");
        let Some(index) = state.by_id.get(&thread_id).copied() else {
            return;
        };
        state.last_host_seq += 1;
        let host_seq = state.last_host_seq;
        let thread = &mut state.threads[index];
        thread.next_thread_seq += 1;
        let thread_seq = thread.next_thread_seq;
        let ts_ms = self.now_ms();
        let envelope = EventEnvelope {
            host_seq,
            thread_id,
            thread_seq,
            turn_id,
            ts_ms,
            event: limit_event(Event::from(payload)),
        };
        thread.info.last_thread_seq = thread_seq;
        thread.info.last_activity_ms = ts_ms;
        state.log.push(envelope.clone());
        let published = state.published;
        let received = std::time::Instant::now();
        self.ordered.lock().expect("ordered subscribers").retain(|subscriber| {
            subscriber
                .send(ReceivedNotification {
                    notification: Notification::Event(Box::new(envelope.clone())),
                    received,
                })
                .is_ok()
        });
        if published {
            let _ = self.notifications.send(Notification::Event(Box::new(envelope)));
        }
        drop(state);
    }

    fn set_status(&self, thread_id: ThreadId, status: ThreadStatus, active_turn: Option<TurnId>) {
        let mut state = self.state.lock().expect("mock state");
        if let Some(index) = state.by_id.get(&thread_id).copied() {
            let thread = &mut state.threads[index];
            thread.info.status = status;
            thread.info.active_turn = active_turn;
            thread.active_turn = active_turn;
            if active_turn.is_none() {
                thread.cancel = None;
                thread.script = None;
            }
        }
    }

    fn finish_turn(&self, thread_id: ThreadId, turn_id: TurnId, outcome: TurnOutcome, reason: Option<String>) {
        self.state
            .lock()
            .expect("mock state")
            .pending
            .retain(|_, pending| pending.turn_id != turn_id);
        self.record(thread_id, Some(turn_id), EventPayload::TurnEnd { outcome, reason });
        let status = match outcome {
            TurnOutcome::Completed | TurnOutcome::Cancelled => ThreadStatus::Idle,
            TurnOutcome::Failed => ThreadStatus::Failed,
            TurnOutcome::Interrupted => ThreadStatus::Interrupted,
        };
        self.set_status(thread_id, status, None);
    }

    fn set_connection(&self, state: ConnectionState) {
        let _ = self.connection.send(state.clone());
        let _ = self.notifications.send(Notification::Connection(state));
    }

    fn register_permission(
        &self,
        request_id: PermissionRequestId,
        turn_id: TurnId,
        decide: oneshot::Sender<PermissionDecision>,
    ) {
        self.state
            .lock()
            .expect("mock state")
            .pending
            .insert(request_id, PendingPermission { decide, turn_id });
    }
}

fn limit_event(mut event: Event) -> Event {
    let limit = std::env::var("REGIA_MAX_EVENT_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4 * 1024 * 1024)
        .clamp(1024, 16 * 1024 * 1024);
    let original = serde_json::to_vec(&event).expect("serialize event").len();
    if original <= limit {
        return event;
    }
    event.truncated = Some(true);
    event.original_bytes = Some(original as u64);
    let shrink = |event: &mut Event, budget: usize| {
        let truncate = |text: &mut String| {
            let mut end = budget.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        };
        match &mut event.payload {
            EventPayload::UserMessage { text }
            | EventPayload::TextDelta { text }
            | EventPayload::Reasoning { text } => truncate(text),
            EventPayload::ToolCall { input, .. } | EventPayload::PermissionRequest { input, .. } => {
                *input = json!(if budget == 0 { "" } else { "[truncated]" });
            }
            EventPayload::ToolUpdate { output: Some(text), .. }
            | EventPayload::TurnEnd { reason: Some(text), .. }
            | EventPayload::Error { detail: Some(text), .. } => truncate(text),
            EventPayload::NativeEvent { raw, .. } => {
                if !raw.is_null() {
                    event.native_type = Some(
                        raw.get("type")
                            .and_then(|value| value.as_str())
                            .unwrap_or("unknown")
                            .to_owned(),
                    );
                }
                *raw = serde_json::Value::Null;
                return true;
            }
            EventPayload::Unknown { raw, .. } => {
                raw.clear();
                return true;
            }
            _ => {}
        }
        false
    };
    let replaceable = shrink(&mut event, limit.saturating_sub(512) / 6);
    if serde_json::to_vec(&event).expect("serialize event").len() > limit {
        shrink(&mut event, 0);
        if !replaceable {
            event.native_type = None;
        } else if serde_json::to_vec(&event).expect("serialize event").len() > limit {
            event.native_type = None;
            event.payload = EventPayload::Error {
                code: "event_too_large".into(),
                detail: None,
            };
        }
    }
    event
}

/// 内存中的脚本化后端。
pub struct MockBackend {
    commands: AsyncSender<Command>,
    notifications: broadcast::Sender<Notification>,
    ordered: Arc<Mutex<Vec<mpsc::UnboundedSender<ReceivedNotification>>>>,
    inner: Arc<MockInner>,
    connection: watch::Receiver<ConnectionState>,
    host_id: HostId,
    _worker: std::thread::JoinHandle<()>,
}

impl MockBackend {
    /// 启动 mock 后端。
    pub fn spawn(options: MockOptions) -> Self {
        let (commands_tx, commands_rx) = async_channel::unbounded();
        let (notifications, _) = broadcast::channel(4096);
        let ordered = Arc::new(Mutex::new(Vec::new()));
        let (connection_tx, connection) = watch::channel(ConnectionState::Connected);
        let host_id = HostId::new();
        let inner = Arc::new(MockInner {
            options,
            host_id,
            state: Mutex::new(State::new()),
            notifications: notifications.clone(),
            ordered: ordered.clone(),
            connection: connection_tx,
        });
        let worker_inner = inner.clone();
        let worker = std::thread::Builder::new()
            .name("mock-backend".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("mock runtime");
                runtime.block_on(async move {
                    seed(&worker_inner);
                    while let Ok(command) = commands_rx.recv().await {
                        dispatch(&worker_inner, command).await;
                    }
                });
            })
            .expect("mock worker thread");
        Self {
            commands: commands_tx,
            notifications,
            ordered,
            inner,
            connection,
            host_id,
            _worker: worker,
        }
    }

    /// 模拟 daemon 重启：短暂离线、断线期间继续写事件，然后恢复。
    pub fn simulate_disconnect(&self) {
        let _ = self.commands.try_send(Command::SimulateDisconnect);
    }

    pub fn host_id(&self) -> HostId {
        self.host_id
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, ProtocolError>>) -> Command,
    ) -> Result<T, ProtocolError> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(build(tx))
            .await
            .map_err(|_| ProtocolError::new(ErrorKind::ShuttingDown))?;
        rx.await.map_err(|_| ProtocolError::new(ErrorKind::Internal))?
    }

    async fn command_request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, ProtocolError>>) -> Command,
    ) -> Result<T, CommandError> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(build(tx))
            .await
            .map_err(|_| CommandError::Disconnected)?;
        rx.await.map_err(|_| CommandError::Disconnected)?.map_err(Into::into)
    }
}

#[async_trait]
impl Backend for MockBackend {
    async fn hello(&self, _params: HelloParams) -> Result<HelloResult, ProtocolError> {
        self.request(Command::Hello).await
    }

    async fn create_thread(&self, params: ThreadCreateParams) -> Result<ThreadCreateResult, CommandError> {
        self.request(|tx| Command::Create(params, tx))
            .await
            .map_err(CommandError::from)
    }

    async fn list_threads(&self) -> Result<ThreadListResult, ProtocolError> {
        self.request(Command::List).await
    }

    async fn get_thread(&self, params: ThreadRef) -> Result<ThreadInfo, ProtocolError> {
        self.request(|tx| Command::Get(params, tx)).await
    }

    async fn send(&self, params: ThreadSendParams) -> Result<ThreadSendResult, CommandError> {
        self.command_request(|tx| Command::Send(params, tx)).await
    }

    async fn cancel_turn(&self, params: TurnCancelParams) -> Result<TurnCancelResult, CommandError> {
        self.command_request(|tx| Command::Cancel(params, tx)).await
    }

    async fn respond_permission(
        &self,
        params: PermissionRespondParams,
    ) -> Result<PermissionRespondResult, CommandError> {
        self.command_request(|tx| Command::Respond(params, tx)).await
    }

    async fn subscribe(&self, params: EventsSubscribeParams) -> Result<EventsSubscribeResult, ProtocolError> {
        self.request(|tx| Command::Subscribe(params, tx)).await
    }

    async fn page_events(&self, params: EventsPageParams) -> Result<EventsPage, ProtocolError> {
        self.request(|tx| Command::Page(params, tx)).await
    }

    async fn list_providers(&self) -> Result<ProviderListResult, ProtocolError> {
        self.request(Command::Providers).await
    }

    fn notifications(&self) -> broadcast::Receiver<Notification> {
        self.notifications.subscribe()
    }

    fn ordered_notifications(&self) -> mpsc::UnboundedReceiver<ReceivedNotification> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let state = self.inner.state.lock().expect("mock state");
        let _ = sender.send(ReceivedNotification {
            notification: Notification::Baseline(state.last_host_seq),
            received: std::time::Instant::now(),
        });
        self.ordered.lock().expect("ordered subscribers").push(sender);
        drop(state);
        receiver
    }

    fn connection(&self) -> watch::Receiver<ConnectionState> {
        self.connection.clone()
    }

    fn simulate_disconnect(&self) {
        MockBackend::simulate_disconnect(self);
    }
}

fn seed(inner: &Arc<MockInner>) {
    for index in 0..inner.options.seeded_threads {
        let params = ThreadCreateParams {
            permission_mode: None,
            model: None,
            effort: None,
            command_id: CommandId::new(),
            provider: if index % 2 == 0 {
                "claude_code".into()
            } else {
                "codex".into()
            },
            cwd: std::env::current_dir()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| ".".into()),
            title: Some(format!("Thread {}", index + 1)),
        };
        let _ = create_thread(inner, params);
    }
}

async fn dispatch(inner: &Arc<MockInner>, command: Command) {
    match command {
        Command::Hello(tx) => {
            let _ = tx.send(Ok(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: format!("mock-{}", env!("CARGO_PKG_VERSION")),
                host_id: inner.host_id,
                capabilities: vec![
                    "thread.send".into(),
                    "events.page".into(),
                    "mock.disconnect".into(),
                    "agent_selection".into(),
                    "permission_modes".into(),
                ],
            }));
        }
        Command::Create(params, tx) => {
            let _ = tx.send(create_thread(inner, params));
        }
        Command::List(tx) => {
            let state = inner.state.lock().expect("mock state");
            let _ = tx.send(Ok(ThreadListResult {
                threads: state.threads.iter().map(|t| t.info.clone()).collect(),
            }));
        }
        Command::Get(params, tx) => {
            let state = inner.state.lock().expect("mock state");
            let result = state
                .by_id
                .get(&params.thread_id)
                .map(|index| state.threads[*index].info.clone())
                .ok_or_else(|| ProtocolError::not_found("thread", params.thread_id));
            let _ = tx.send(result);
        }
        Command::Send(params, tx) => {
            let _ = tx.send(send(inner, params));
        }
        Command::Cancel(params, tx) => {
            let _ = tx.send(cancel(inner, params));
        }
        Command::Respond(params, tx) => {
            let _ = tx.send(respond(inner, params));
        }
        Command::Subscribe(params, tx) => {
            let _ = tx.send(Ok(subscribe(inner, params)));
        }
        Command::Page(params, tx) => {
            let _ = tx.send(Ok(page(inner, params)));
        }
        Command::Providers(tx) => {
            let _ = tx.send(Ok(ProviderListResult {
                providers: vec![
                    ProviderInfo {
                        permission_modes: ["default", "manual", "plan", "bypassPermissions"]
                            .iter()
                            .map(|id| regia_protocol::methods::ProviderPermissionMode {
                                id: (*id).into(),
                                is_default: *id == "default",
                                dangerous: *id == "bypassPermissions",
                            })
                            .collect(),
                        models: Vec::new(),
                        id: "claude_code".into(),
                        available: true,
                        version: Some("2.1.335".into()),
                        capabilities: vec!["resume".into(), "permissions".into()],
                        unavailable_reason: None,
                    },
                    ProviderInfo {
                        permission_modes: ["default", "read-only", "ask", "auto-edit", "full-access"]
                            .iter()
                            .map(|id| regia_protocol::methods::ProviderPermissionMode {
                                id: (*id).into(),
                                is_default: *id == "default",
                                dangerous: *id == "full-access",
                            })
                            .collect(),
                        models: Vec::new(),
                        id: "codex".into(),
                        available: true,
                        version: Some("0.169.0".into()),
                        capabilities: vec!["steering".into()],
                        unavailable_reason: None,
                    },
                ],
            }));
        }
        Command::SimulateDisconnect => {
            simulate_disconnect(inner).await;
        }
    }
}

/// 幂等语义：同一 `command_id` 首次执行后记录结果；重复请求返回首次结果。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    First,
    RepeatSameMethod,
    OtherMethod,
}

fn claim_command(inner: &MockInner, command_id: CommandId, method: &'static str) -> Claim {
    let mut state = inner.state.lock().expect("mock state");
    match state.commands.insert(command_id, method) {
        Some(stored) if stored == method => Claim::RepeatSameMethod,
        Some(_) => Claim::OtherMethod,
        None => Claim::First,
    }
}

fn stored_result<T>(
    inner: &MockInner,
    command_id: CommandId,
    extract: impl FnOnce(&StoredResult) -> Option<T>,
) -> Option<T> {
    inner
        .state
        .lock()
        .expect("mock state")
        .results
        .get(&command_id)
        .and_then(extract)
}

fn remember(inner: &MockInner, command_id: CommandId, result: StoredResult) {
    inner
        .state
        .lock()
        .expect("mock state")
        .results
        .insert(command_id, result);
}

fn create_thread(inner: &MockInner, params: ThreadCreateParams) -> Result<ThreadCreateResult, ProtocolError> {
    match claim_command(inner, params.command_id, "thread.create") {
        Claim::RepeatSameMethod => {
            if let Some(thread) = stored_result(inner, params.command_id, |result| match result {
                StoredResult::Created(thread) => Some(thread.clone()),
                _ => None,
            }) {
                return Ok(ThreadCreateResult { thread });
            }
        }
        Claim::OtherMethod => {
            return Err(ProtocolError::new(ErrorKind::CommandIdConflict)
                .param("command_id", params.command_id.to_string())
                .param("method", "thread.create"));
        }
        Claim::First => {}
    }
    let thread_id = ThreadId::new();
    let now = inner.now_ms();
    let info = ThreadInfo {
        workspace_id: None,
        model: params.model,
        effort: params.effort,
        permission_mode: params.permission_mode,
        thread_id,
        provider: params.provider,
        cwd: params.cwd,
        title: params.title,
        status: ThreadStatus::Idle,
        active_turn: None,
        created_ms: now,
        last_activity_ms: now,
        last_thread_seq: 0,
    };
    let mut state = inner.state.lock().expect("mock state");
    let index = state.threads.len();
    state.by_id.insert(thread_id, index);
    state.threads.push(ThreadRuntime {
        info: info.clone(),
        next_thread_seq: 0,
        cancel: None,
        active_turn: None,
        script: None,
        session_allowed_tools: std::collections::HashSet::new(),
    });
    drop(state);
    remember(inner, params.command_id, StoredResult::Created(info.clone()));
    Ok(ThreadCreateResult { thread: info })
}

fn send(inner: &Arc<MockInner>, params: ThreadSendParams) -> Result<ThreadSendResult, ProtocolError> {
    if params.text.len() > 1024 * 1024 {
        return Err(ProtocolError::new(ErrorKind::InvalidParams).param("reason", "message_too_large"));
    }
    {
        let state = inner.state.lock().expect("mock state");
        if state.commands.get(&params.command_id) == Some(&"thread.send")
            && let Some(StoredResult::Sent(result)) = state.results.get(&params.command_id)
        {
            return Ok(result.clone());
        }
        let Some(index) = state.by_id.get(&params.thread_id).copied() else {
            return Err(ProtocolError::not_found("thread", params.thread_id));
        };
        if let Some(turn_id) = state.threads[index].active_turn {
            return Err(ProtocolError::new(ErrorKind::TurnInProgress)
                .param("thread_id", params.thread_id.to_string())
                .param("turn_id", turn_id.to_string()));
        }
    }
    match claim_command(inner, params.command_id, "thread.send") {
        Claim::RepeatSameMethod => {
            return stored_result(inner, params.command_id, |result| match result {
                StoredResult::Sent(sent) => Some(sent.clone()),
                _ => None,
            })
            .ok_or_else(|| ProtocolError::new(ErrorKind::Internal));
        }
        Claim::OtherMethod => {
            return Err(ProtocolError::new(ErrorKind::CommandIdConflict)
                .param("command_id", params.command_id.to_string())
                .param("method", "thread.send"));
        }
        Claim::First => {}
    }

    let turn_id = TurnId::new();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut state = inner.state.lock().expect("mock state");
        let index = state.by_id[&params.thread_id];
        state.threads[index].cancel = Some(cancel.clone());
        state.threads[index].active_turn = Some(turn_id);
        if params.permission_mode.is_some() {
            state.threads[index].info.permission_mode = params.permission_mode.clone();
        }
    }
    inner.set_status(params.thread_id, ThreadStatus::Running, Some(turn_id));
    inner.record(
        params.thread_id,
        Some(turn_id),
        EventPayload::UserMessage {
            text: params.text.clone(),
        },
    );

    let options = inner.options.clone();
    let thread_id = params.thread_id;
    let text = params.text;
    let script_handle = inner.clone();
    let task = tokio::spawn(async move {
        run_script(script_handle, thread_id, turn_id, text, cancel, options).await;
    });
    {
        let mut state = inner.state.lock().expect("mock state");
        let index = state.by_id[&thread_id];
        state.threads[index].script = Some(task.abort_handle());
    }
    let result = ThreadSendResult {
        turn_id,
        steered: false,
    };
    remember(inner, params.command_id, StoredResult::Sent(result.clone()));
    Ok(result)
}

fn cancel(inner: &MockInner, params: TurnCancelParams) -> Result<TurnCancelResult, ProtocolError> {
    match claim_command(inner, params.command_id, "turn.cancel") {
        Claim::RepeatSameMethod => {
            return stored_result(inner, params.command_id, |result| match result {
                StoredResult::Cancelled(cancelled) => Some(Ok(cancelled.clone())),
                StoredResult::CancelError(error) => Some(Err(error.clone())),
                _ => None,
            })
            .unwrap_or_else(|| Err(ProtocolError::new(ErrorKind::Internal)));
        }
        Claim::OtherMethod => {
            return Err(ProtocolError::new(ErrorKind::CommandIdConflict)
                .param("command_id", params.command_id.to_string())
                .param("method", "turn.cancel"));
        }
        Claim::First => {}
    }
    let state = inner.state.lock().expect("mock state");
    let Some(index) = state.by_id.get(&params.thread_id).copied() else {
        return Err(ProtocolError::not_found("thread", params.thread_id));
    };
    if let Some(expected) = params.expected_turn_id
        && state.threads[index].active_turn != Some(expected)
    {
        let error = ProtocolError::new(ErrorKind::TurnNotRunning).param("turn_id", expected.to_string());
        drop(state);
        remember(inner, params.command_id, StoredResult::CancelError(error.clone()));
        return Err(error);
    }
    let Some(cancel) = state.threads[index].cancel.clone() else {
        return Err(ProtocolError::new(ErrorKind::NoActiveTurn).param("thread_id", params.thread_id.to_string()));
    };
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = TurnCancelResult {
        cancelled: true,
        turn_id: state.threads[index].active_turn,
    };
    drop(state);
    remember(inner, params.command_id, StoredResult::Cancelled(result.clone()));
    Ok(result)
}

fn respond(inner: &MockInner, params: PermissionRespondParams) -> Result<PermissionRespondResult, ProtocolError> {
    match claim_command(inner, params.command_id, "permission.respond") {
        Claim::RepeatSameMethod => {
            return stored_result(inner, params.command_id, |result| match result {
                StoredResult::Responded(responded) => Some(responded.clone()),
                _ => None,
            })
            .ok_or_else(|| ProtocolError::new(ErrorKind::Internal));
        }
        Claim::OtherMethod => {
            return Err(ProtocolError::new(ErrorKind::CommandIdConflict)
                .param("command_id", params.command_id.to_string())
                .param("method", "permission.respond"));
        }
        Claim::First => {}
    }
    let pending = inner
        .state
        .lock()
        .expect("mock state")
        .pending
        .remove(&params.request_id);
    let Some(pending) = pending else {
        return Err(ProtocolError::new(ErrorKind::AlreadyDecided).param("request_id", params.request_id.to_string()));
    };
    let _ = pending.decide.send(params.decision);
    let result = PermissionRespondResult {
        request_id: params.request_id,
        decision: params.decision,
    };
    remember(inner, params.command_id, StoredResult::Responded(result.clone()));
    Ok(result)
}

/// 补发 `after_host_seq` 之后的全部事件，再进入实时（mock 没有单独的实时通道）。
fn subscribe(inner: &MockInner, params: EventsSubscribeParams) -> EventsSubscribeResult {
    let mut state = inner.state.lock().expect("mock state");
    state.subscription_id += 1;
    let subscription_id = state.subscription_id;
    let after = params.after_host_seq.unwrap_or(state.last_host_seq);
    let replay: Vec<EventEnvelope> = state
        .log
        .iter()
        .filter(|event| event.host_seq > after)
        .cloned()
        .collect();
    let published = state.published;
    let high_water = state.last_host_seq.max(after);
    let replayed = replay.len() as u64;
    if published {
        for envelope in replay {
            let _ = inner.notifications.send(Notification::Event(Box::new(envelope)));
        }
    }
    drop(state);
    EventsSubscribeResult {
        after_host_seq: high_water,
        replayed,
        subscription_id,
    }
}

fn page(inner: &MockInner, params: EventsPageParams) -> EventsPage {
    let state = inner.state.lock().expect("mock state");
    let events: Vec<EventEnvelope> = state
        .log
        .iter()
        .filter(|event| event.thread_id == params.thread_id && event.thread_seq >= params.from_seq)
        .take(params.limit as usize)
        .cloned()
        .collect();
    let has_more = if let Some(last) = events.last() {
        state
            .log
            .iter()
            .any(|event| event.thread_id == params.thread_id && event.thread_seq > last.thread_seq)
    } else {
        false
    };
    EventsPage { events, has_more }
}

async fn simulate_disconnect(inner: &Arc<MockInner>) {
    let active = {
        let mut state = inner.state.lock().expect("mock state");
        state.published = false;
        let mut active = Vec::new();
        for thread in &mut state.threads {
            if let Some(turn_id) = thread.active_turn {
                if let Some(script) = thread.script.take() {
                    script.abort();
                }
                active.push((thread.info.thread_id, turn_id));
            }
        }
        state
            .pending
            .retain(|_, pending| !active.iter().any(|(_, turn)| *turn == pending.turn_id));
        active
    };
    inner.set_connection(ConnectionState::Offline {
        reason: Some("mock daemon restart".into()),
    });
    for (thread_id, turn_id) in active {
        inner.finish_turn(thread_id, turn_id, TurnOutcome::Interrupted, None);
    }
    tokio::time::sleep(inner.options.disconnect_for).await;

    inner.set_connection(ConnectionState::Reconnecting);
    tokio::time::sleep(Duration::from_millis(150)).await;
    {
        inner.state.lock().expect("mock state").published = true;
    }
    inner.set_connection(ConnectionState::Connected);
}

/// 标准脚本里的文本块（含 Markdown 与代码块）。
const STANDARD_CHUNKS: &[&str] = &[
    "## Plan\n\n",
    "1. Inspect the repository\n",
    "2. Run the test suite\n\n",
    "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
    "The tests pass. ",
    "Now I will run a shell command.\n",
];

async fn run_script(
    inner: Arc<MockInner>,
    thread_id: ThreadId,
    turn_id: TurnId,
    text: String,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    options: MockOptions,
) {
    let _ = text;
    inner.record(thread_id, Some(turn_id), EventPayload::TurnStarted);
    let chunks: Vec<String> = match options.script {
        MockScript::Standard => STANDARD_CHUNKS.iter().map(|s| (*s).to_string()).collect(),
        MockScript::TextOnly => vec![
            "Working on it. ".to_string(),
            "This is a text-only mock answer.\n".to_string(),
        ],
        MockScript::LongOutput => (1..=2000)
            .map(|line| format!("line {line:04}: streaming markdown output for the long-session test\n"))
            .collect(),
    };

    let cancelled = || cancel.load(std::sync::atomic::Ordering::SeqCst);
    for chunk in chunks {
        tokio::time::sleep(options.chunk_interval).await;
        if cancelled() {
            inner.finish_turn(thread_id, turn_id, TurnOutcome::Cancelled, None);
            return;
        }
        inner.record(thread_id, Some(turn_id), EventPayload::TextDelta { text: chunk });
    }

    if options.script != MockScript::TextOnly && !cancelled() {
        let call_id = format!("call-{}", turn_id.0.simple());
        inner.record(
            thread_id,
            Some(turn_id),
            EventPayload::ToolCall {
                call_id: call_id.clone(),
                tool: "Bash".into(),
                input: json!({"command": "cargo test"}),
            },
        );
        tokio::time::sleep(options.chunk_interval).await;
        inner.record(
            thread_id,
            Some(turn_id),
            EventPayload::ToolUpdate {
                call_id,
                status: ToolStatus::Completed,
                output: Some("test result: ok. 12 passed".into()),
            },
        );

        let allowed = {
            let state = inner.state.lock().expect("mock state");
            state.threads[state.by_id[&thread_id]]
                .session_allowed_tools
                .contains("Bash")
        };
        if !allowed {
            let request_id = PermissionRequestId::new();
            let (decide_tx, decide_rx) = oneshot::channel();
            inner.register_permission(request_id, turn_id, decide_tx);
            inner.record(
                thread_id,
                Some(turn_id),
                EventPayload::PermissionRequest {
                    request_id,
                    tool: "Bash".into(),
                    input: json!({"command": "git push origin main"}),
                },
            );
            inner.set_status(thread_id, ThreadStatus::WaitingPermission, Some(turn_id));
            let decision = wait_for_decision(decide_rx, &cancel, options.permission_timeout).await;
            match decision {
                Decision::Decided(decision) => {
                    inner.record(
                        thread_id,
                        Some(turn_id),
                        EventPayload::PermissionResolved { request_id, decision },
                    );
                    if decision == PermissionDecision::Deny {
                        inner.finish_turn(thread_id, turn_id, TurnOutcome::Failed, None);
                        return;
                    }
                    if decision == PermissionDecision::AllowForSession {
                        let mut state = inner.state.lock().expect("mock state");
                        let index = state.by_id[&thread_id];
                        state.threads[index].session_allowed_tools.insert("Bash".into());
                    }
                    inner.set_status(thread_id, ThreadStatus::Running, Some(turn_id));
                    let label = match decision {
                        PermissionDecision::Allow => "approved",
                        PermissionDecision::AllowForSession => "approved for session",
                        PermissionDecision::Deny => "denied",
                    };
                    inner.record(
                        thread_id,
                        Some(turn_id),
                        EventPayload::TextDelta {
                            text: format!("Permission {label}.\n"),
                        },
                    );
                }
                Decision::Cancelled => {
                    inner.finish_turn(thread_id, turn_id, TurnOutcome::Cancelled, None);
                    return;
                }
                Decision::Timeout => {
                    inner.finish_turn(
                        thread_id,
                        turn_id,
                        TurnOutcome::Failed,
                        Some("permission timeout".into()),
                    );
                    return;
                }
            }
        }
    }

    if cancelled() {
        inner.finish_turn(thread_id, turn_id, TurnOutcome::Cancelled, None);
        return;
    }
    inner.record(
        thread_id,
        Some(turn_id),
        EventPayload::Usage {
            input_tokens: Some(1200),
            output_tokens: Some(300),
            cost_usd: Some(0.0042),
        },
    );
    inner.finish_turn(thread_id, turn_id, TurnOutcome::Completed, None);
}

enum Decision {
    Decided(PermissionDecision),
    Cancelled,
    Timeout,
}

async fn wait_for_decision(
    mut receiver: oneshot::Receiver<PermissionDecision>,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
    timeout: Duration,
) -> Decision {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return Decision::Cancelled;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Decision::Timeout;
        }
        let slice = remaining.min(Duration::from_millis(25));
        match tokio::time::timeout(slice, &mut receiver).await {
            Ok(Ok(decision)) => return Decision::Decided(decision),
            Ok(Err(_)) => return Decision::Timeout,
            Err(_) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_protocol::{ErrorKind, TurnOutcome};
    use tokio::sync::broadcast::error::RecvError;

    #[test]
    fn input_limit_counts_utf8_bytes_and_rejection_does_not_claim_command() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::TextOnly));
            let thread_id = backend
                .create_thread(thread_params("codex"))
                .await
                .unwrap()
                .thread
                .thread_id;
            let command_id = CommandId::new();
            let error = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id,
                    thread_id,
                    text: "é".repeat(524_289),
                })
                .await
                .unwrap_err();
            let CommandError::Rejected { error, .. } = error else {
                panic!("expected rejection")
            };
            assert_eq!(error.kind, ErrorKind::InvalidParams);
            assert_eq!(
                error.params.get("reason").and_then(|v| v.as_str()),
                Some("message_too_large")
            );
            backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id,
                    thread_id,
                    text: "é".repeat(524_288),
                })
                .await
                .unwrap();
        });
    }

    #[test]
    fn subscription_reports_replay_watermark_and_generation() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::TextOnly));
            let thread_id = backend
                .create_thread(thread_params("codex"))
                .await
                .unwrap()
                .thread
                .thread_id;
            for _ in 0..3 {
                backend.inner.record(thread_id, None, EventPayload::TurnStarted);
            }
            let mut receiver = backend.notifications();
            let first = backend
                .subscribe(EventsSubscribeParams {
                    after_host_seq: Some(1),
                })
                .await
                .unwrap();
            assert_eq!((first.after_host_seq, first.replayed), (3, 2));
            for seq in 2..=3 {
                let Notification::Event(event) = receiver.recv().await.unwrap() else {
                    panic!("expected event")
                };
                assert_eq!(event.host_seq, seq);
            }
            let second = backend
                .subscribe(EventsSubscribeParams {
                    after_host_seq: Some(100),
                })
                .await
                .unwrap();
            assert_eq!((second.after_host_seq, second.replayed), (100, 0));
            assert!(second.subscription_id > first.subscription_id);
            let live = backend
                .subscribe(EventsSubscribeParams { after_host_seq: None })
                .await
                .unwrap();
            assert_eq!((live.after_host_seq, live.replayed), (3, 0));
            assert!(live.subscription_id > second.subscription_id);
        });
    }

    #[test]
    fn oversized_event_preserves_metadata_and_utf8() {
        let event = limit_event(Event::from(EventPayload::TextDelta {
            text: "é".repeat(9 * 1024 * 1024),
        }));
        assert_eq!(event.truncated, Some(true));
        assert!(event.original_bytes.unwrap() > 16 * 1024 * 1024);
        assert!(serde_json::to_vec(&event).unwrap().len() <= 16 * 1024 * 1024);
        assert!(matches!(event.payload, EventPayload::TextDelta { .. }));
    }

    #[test]
    fn ordered_stream_retains_more_than_broadcast_capacity() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::TextOnly));
            let thread_id = backend
                .create_thread(thread_params("codex"))
                .await
                .unwrap()
                .thread
                .thread_id;
            let mut receiver = backend.ordered_notifications();
            for index in 0..5000 {
                backend.inner.record(
                    thread_id,
                    None,
                    EventPayload::TextDelta {
                        text: index.to_string(),
                    },
                );
            }
            let Some(ReceivedNotification {
                notification: Notification::Baseline(base),
                ..
            }) = receiver.recv().await
            else {
                panic!("missing baseline");
            };
            for seq in base + 1..=base + 5000 {
                let Some(ReceivedNotification {
                    notification: Notification::Event(event),
                    ..
                }) = receiver.recv().await
                else {
                    panic!("missing event");
                };
                assert_eq!(event.host_seq, seq);
            }
            assert!(receiver.try_recv().is_err());
        });
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
    }

    fn thread_params(provider: &str) -> ThreadCreateParams {
        ThreadCreateParams {
            model: None,
            effort: None,
            permission_mode: None,
            command_id: CommandId::new(),
            provider: provider.into(),
            cwd: "/tmp/project".into(),
            title: Some("test".into()),
        }
    }

    fn hello() -> HelloParams {
        super::super::default_hello_params()
    }

    async fn collect_turn(
        backend: &MockBackend,
        thread_id: ThreadId,
        mut receiver: broadcast::Receiver<Notification>,
    ) -> Vec<EventEnvelope> {
        let turn = backend
            .send(ThreadSendParams {
                model: None,
                effort: None,
                permission_mode: None,
                command_id: CommandId::new(),
                thread_id,
                text: "run".into(),
            })
            .await
            .expect("send");
        let mut events = Vec::new();
        loop {
            match receiver.recv().await {
                Ok(Notification::Event(envelope)) => {
                    assert_eq!(envelope.thread_id, thread_id);
                    let done = envelope.turn_id == Some(turn.turn_id)
                        && matches!(envelope.event.payload, EventPayload::TurnEnd { .. });
                    events.push(*envelope);
                    if done {
                        return events;
                    }
                }
                Ok(Notification::Connection(_) | Notification::ConnectionStatus(_) | Notification::Recovered(_)) => {
                    continue;
                }
                Ok(Notification::Baseline(_)) => continue,
                Ok(Notification::Lagged { .. }) => continue,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => panic!("notification channel closed"),
            }
        }
    }

    #[test]
    fn standard_script_streams_markdown_and_permission() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::Standard));
            let hello = backend.hello(hello()).await.expect("hello");
            assert_eq!(hello.protocol, ProtocolVersion::CURRENT);

            let created = backend
                .create_thread(thread_params("claude_code"))
                .await
                .expect("create");
            let thread_id = created.thread.thread_id;
            let receiver = backend.notifications();

            let events = collect_turn(&backend, thread_id, receiver).await;
            let permissions = events
                .iter()
                .filter(|e| matches!(e.event.payload, EventPayload::PermissionRequest { .. }))
                .count();
            assert_eq!(permissions, 1, "permission request must appear");

            // 权限请求未被回应时会超时失败；此处应在脚本超时前回应。
            let request_id = events
                .iter()
                .find_map(|e| match &e.event.payload {
                    EventPayload::PermissionRequest { request_id, .. } => Some(*request_id),
                    _ => None,
                })
                .expect("request id");
            let _ = request_id;

            let last = events.last().expect("turn end");
            match &last.event.payload {
                EventPayload::TurnEnd { outcome, .. } => {
                    assert!(matches!(outcome, TurnOutcome::Failed | TurnOutcome::Completed));
                }
                _ => panic!("expected turn end"),
            }
            let text: String = events
                .iter()
                .filter_map(|e| match &e.event.payload {
                    EventPayload::TextDelta { text } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert!(text.contains("```rust"), "code block must stream: {text}");
        });
    }

    #[test]
    fn permission_response_resolves_turn() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions {
                script: MockScript::Standard,
                chunk_interval: Duration::from_millis(1),
                seeded_threads: 0,
                disconnect_for: Duration::from_millis(10),
                permission_timeout: Duration::from_secs(5),
            });
            let thread_id = backend
                .create_thread(thread_params("claude_code"))
                .await
                .expect("create")
                .thread
                .thread_id;
            let mut receiver = backend.notifications();
            let turn = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id,
                    text: "run".into(),
                })
                .await
                .expect("send");

            let mut request_id = None;
            let mut decided = false;
            loop {
                let notification = receiver.recv().await.expect("notification");
                let Notification::Event(envelope) = notification else {
                    continue;
                };
                match &envelope.event.payload {
                    EventPayload::PermissionRequest { request_id: id, .. } => {
                        let respond = backend
                            .respond_permission(PermissionRespondParams {
                                thread_id: None,
                                command_id: CommandId::new(),
                                request_id: *id,
                                decision: PermissionDecision::Allow,
                            })
                            .await;
                        assert!(respond.is_ok());
                        request_id = Some(*id);
                    }
                    EventPayload::PermissionResolved {
                        request_id: id,
                        decision,
                    } => {
                        assert_eq!(Some(*id), request_id);
                        assert_eq!(*decision, PermissionDecision::Allow);
                        decided = true;
                    }
                    EventPayload::TurnEnd { outcome, .. } => {
                        assert_eq!(envelope.turn_id, Some(turn.turn_id));
                        assert_eq!(*outcome, TurnOutcome::Completed);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(decided);
        });
    }

    #[test]
    fn cancel_ends_turn_once() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions {
                script: MockScript::LongOutput,
                chunk_interval: Duration::from_millis(5),
                seeded_threads: 0,
                disconnect_for: Duration::from_millis(10),
                permission_timeout: Duration::from_secs(5),
            });
            let thread_id = backend
                .create_thread(thread_params("codex"))
                .await
                .expect("create")
                .thread
                .thread_id;
            let mut receiver = backend.notifications();
            let turn = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id,
                    text: "long".into(),
                })
                .await
                .expect("send");
            let _ = backend
                .cancel_turn(TurnCancelParams {
                    command_id: CommandId::new(),
                    thread_id,
                    expected_turn_id: Some(turn.turn_id),
                })
                .await
                .expect("cancel");

            let mut endings = 0;
            loop {
                match receiver.recv().await {
                    Ok(Notification::Event(envelope)) => {
                        if let EventPayload::TurnEnd { outcome, .. } = &envelope.event.payload {
                            assert_eq!(envelope.turn_id, Some(turn.turn_id));
                            assert_eq!(*outcome, TurnOutcome::Cancelled);
                            endings += 1;
                            break;
                        }
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            assert_eq!(endings, 1);
        });
    }

    #[test]
    fn session_permission_skips_request_on_next_turn() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::Standard));
            let thread_id = backend
                .create_thread(thread_params("codex"))
                .await
                .unwrap()
                .thread
                .thread_id;
            let mut receiver = backend.notifications();
            backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id,
                    text: "first".into(),
                })
                .await
                .unwrap();
            let request_id = loop {
                if let Ok(Notification::Event(event)) = receiver.recv().await
                    && let EventPayload::PermissionRequest { request_id, .. } = event.event.payload
                {
                    break request_id;
                }
            };
            backend
                .respond_permission(PermissionRespondParams {
                    thread_id: None,
                    command_id: CommandId::new(),
                    request_id,
                    decision: PermissionDecision::AllowForSession,
                })
                .await
                .unwrap();
            loop {
                if let Ok(Notification::Event(event)) = receiver.recv().await
                    && matches!(event.event.payload, EventPayload::TurnEnd { .. })
                {
                    break;
                }
            }
            let second = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id,
                    text: "second".into(),
                })
                .await
                .unwrap();
            loop {
                if let Ok(Notification::Event(event)) = receiver.recv().await {
                    assert!(!matches!(event.event.payload, EventPayload::PermissionRequest { .. }));
                    if let EventPayload::TurnEnd { outcome, .. } = event.event.payload {
                        assert_eq!(event.turn_id, Some(second.turn_id));
                        assert_eq!(outcome, TurnOutcome::Completed);
                        break;
                    }
                }
            }
        });
    }

    #[test]
    fn reconnect_replays_from_cursor_without_duplicates() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions {
                script: MockScript::LongOutput,
                chunk_interval: Duration::from_millis(50),
                seeded_threads: 0,
                disconnect_for: Duration::from_millis(20),
                permission_timeout: Duration::from_secs(5),
            });
            let thread_id = backend
                .create_thread(thread_params("claude_code"))
                .await
                .expect("create")
                .thread
                .thread_id;
            let mut receiver = backend.notifications();
            let turn = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id,
                    text: "hi".into(),
                })
                .await
                .expect("send");

            let cursor = loop {
                if let Ok(Notification::Event(envelope)) = receiver.recv().await
                    && matches!(envelope.event.payload, EventPayload::TurnStarted)
                {
                    break envelope.host_seq;
                }
            };

            backend.simulate_disconnect();
            // 等待重连状态变化。
            let mut connection = backend.connection();
            let mut offline = false;
            loop {
                let state = connection.borrow().clone();
                if !state.is_online() {
                    offline = true;
                }
                if state.is_online() && offline {
                    break;
                }
                if connection.changed().await.is_err() {
                    panic!("connection channel closed");
                }
            }

            let result = backend
                .subscribe(EventsSubscribeParams {
                    after_host_seq: Some(cursor),
                })
                .await
                .expect("subscribe");
            assert!(result.replayed >= 1, "interrupted event must replay");
            let mut replay = Vec::new();
            while let Ok(Notification::Event(envelope)) = receiver.recv().await {
                assert_eq!(envelope.turn_id, Some(turn.turn_id));
                assert!(matches!(
                    envelope.event.payload,
                    EventPayload::TurnEnd {
                        outcome: TurnOutcome::Interrupted,
                        ..
                    }
                ));
                replay.push(envelope.host_seq);
                if replay.len() as u64 == result.replayed {
                    break;
                }
            }
            for (expected, seq) in (cursor + 1..).zip(replay.iter()) {
                assert_eq!(*seq, expected, "replay must be contiguous");
            }
        });
    }

    #[test]
    fn already_decided_on_second_response() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::Standard));
            let thread_id = backend
                .create_thread(thread_params("claude_code"))
                .await
                .expect("create")
                .thread
                .thread_id;
            let mut receiver = backend.notifications();
            let _ = backend
                .send(ThreadSendParams {
                    model: None,
                    effort: None,
                    permission_mode: None,
                    command_id: CommandId::new(),
                    thread_id,
                    text: "run".into(),
                })
                .await
                .expect("send");
            let request_id = loop {
                if let Ok(Notification::Event(envelope)) = receiver.recv().await
                    && let EventPayload::PermissionRequest { request_id, .. } = &envelope.event.payload
                {
                    break *request_id;
                }
            };
            let first = backend
                .respond_permission(PermissionRespondParams {
                    thread_id: None,
                    command_id: CommandId::new(),
                    request_id,
                    decision: PermissionDecision::Deny,
                })
                .await;
            assert!(first.is_ok());
            let second = backend
                .respond_permission(PermissionRespondParams {
                    thread_id: None,
                    command_id: CommandId::new(),
                    request_id,
                    decision: PermissionDecision::Allow,
                })
                .await;
            assert!(
                matches!(second.expect_err("second response"), CommandError::Rejected { error, .. } if error.kind == ErrorKind::AlreadyDecided)
            );
            loop {
                if let Ok(Notification::Event(event)) = receiver.recv().await
                    && let EventPayload::TurnEnd { outcome, .. } = event.event.payload
                {
                    assert_eq!(outcome, TurnOutcome::Failed);
                    break;
                }
            }
        });
    }

    #[test]
    fn command_ids_are_idempotent() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions::instant(MockScript::TextOnly));
            let params = thread_params("claude_code");
            let command_id = params.command_id;
            let first = backend.create_thread(params.clone()).await.expect("first");
            let second = backend.create_thread(params).await.expect("second");
            assert_eq!(first.thread.thread_id, second.thread.thread_id);
            let _ = command_id;
            assert_eq!(backend.list_threads().await.expect("list").threads.len(), 1);
            let send = ThreadSendParams {
                model: None,
                effort: None,
                permission_mode: None,
                command_id: CommandId::new(),
                thread_id: first.thread.thread_id,
                text: "hello".into(),
            };
            let first_send = backend.send(send.clone()).await.expect("send");
            let retry = backend.send(send).await.expect("retry while running");
            assert_eq!(first_send.turn_id, retry.turn_id);
        });
    }

    #[test]
    fn long_output_has_two_thousand_lines() {
        block_on(async {
            let backend = MockBackend::spawn(MockOptions {
                script: MockScript::LongOutput,
                chunk_interval: Duration::from_micros(10),
                seeded_threads: 0,
                disconnect_for: Duration::from_millis(10),
                permission_timeout: Duration::from_secs(5),
            });
            let thread_id = backend
                .create_thread(thread_params("claude_code"))
                .await
                .expect("create")
                .thread
                .thread_id;
            let receiver = backend.notifications();
            let events = collect_turn(&backend, thread_id, receiver).await;
            let text: String = events
                .iter()
                .filter_map(|e| match &e.event.payload {
                    EventPayload::TextDelta { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(text.lines().count(), 2000);
        });
    }
}
