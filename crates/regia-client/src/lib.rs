//! Asynchronous client for the Regia daemon.
//!
//! A client and its clones share one connection. Commands are never retried automatically.
use regia_protocol::{
    EventEnvelope, ProtocolError, ProtocolVersion,
    ids::CommandId,
    methods::{self, EventsSubscribeResult, HelloParams, HelloResult},
    rpc::{Message, Request, RequestId},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    net::UnixStream,
    process::{Child, Command},
    sync::{Notify, OnceCell, mpsc, oneshot},
};

/// Errors returned by the client.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The transport closed or could not be opened.
    #[error("disconnected: {0}")]
    Disconnected(String),
    /// The daemon returned a structured protocol error.
    #[error("{0}")]
    Protocol(#[from] ProtocolError),
    /// A malformed message was received or supplied.
    #[error("invalid message: {0}")]
    InvalidMessage(#[from] serde_json::Error),
    /// The daemon's protocol major version differs from the client's.
    #[error("protocol_incompatible")]
    Incompatible {
        client: ProtocolVersion,
        daemon: ProtocolVersion,
    },
    /// Only one event subscription can be active on a daemon connection.
    #[error("subscription already active")]
    SubscriptionActive,
}
/// Configures a reconnectable transport.
#[derive(Debug, Clone)]
pub enum Transport {
    /// Connect to a Unix domain socket.
    Unix(PathBuf),
    /// Spawn a fresh command on every connection, without a shell.
    Stdio { program: String, args: Vec<String> },
}
impl Transport {
    /// Resolve the daemon's default socket path from `XDG_RUNTIME_DIR`.
    pub fn default_socket() -> Result<Self, Error> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| Error::Disconnected("XDG_RUNTIME_DIR is not set".into()))?;
        Ok(Self::Unix(PathBuf::from(runtime).join("regia/regiad.sock")))
    }
}
/// Exponential reconnect delay bounds.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub initial: Duration,
    pub maximum: Duration,
}
impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(50),
            maximum: Duration::from_secs(5),
        }
    }
}
/// A cloneable client. All clones share one connection and one active subscription.
#[derive(Debug, Clone)]
pub struct Client {
    inner: Arc<Inner>,
}
#[derive(Debug)]
struct Inner {
    transport: Transport,
    backoff: Backoff,
    handshake_timeout: Duration,
    subscribe_timeout: Duration,
    max_events: usize,
    max_bytes: usize,
    sender: OnceCell<mpsc::UnboundedSender<Action>>,
}
impl Client {
    /// Create a lazy client with the given transport.
    pub fn new(transport: Transport) -> Self {
        Self {
            inner: Arc::new(Inner {
                transport,
                backoff: Backoff::default(),
                handshake_timeout: Duration::from_secs(10),
                subscribe_timeout: Duration::from_secs(10),
                max_events: 4096,
                max_bytes: 32 * 1024 * 1024,
                sender: OnceCell::new(),
            }),
        }
    }
    /// Configure reconnect delays before cloning or using the client.
    pub fn with_backoff(mut self, backoff: Backoff) -> Self {
        Arc::get_mut(&mut self.inner).expect("configure before cloning").backoff = backoff;
        self
    }
    /// Set the total connection and hello deadline before cloning or using the client.
    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure before cloning")
            .handshake_timeout = timeout;
        self
    }
    /// Configure the subscription acknowledgement deadline.
    pub fn with_subscribe_timeout(mut self, timeout: Duration) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure before cloning")
            .subscribe_timeout = timeout;
        self
    }
    /// Configure maximum queued event count and serialized bytes (at least 512 bytes).
    pub fn with_subscription_limits(mut self, events: usize, bytes: usize) -> Self {
        assert!(events > 0 && bytes >= 512);
        let inner = Arc::get_mut(&mut self.inner).expect("configure before cloning");
        inner.max_events = events;
        inner.max_bytes = bytes;
        self
    }
    async fn sender(&self) -> &mpsc::UnboundedSender<Action> {
        self.inner
            .sender
            .get_or_init(|| async {
                let (tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(run(
                    self.inner.transport.clone(),
                    self.inner.backoff,
                    self.inner.handshake_timeout,
                    self.inner.subscribe_timeout,
                    rx,
                ));
                tx
            })
            .await
    }
    async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let (tx, rx) = oneshot::channel();
        self.sender()
            .await
            .send(Action::Request {
                method: method.into(),
                params,
                reply: tx,
            })
            .map_err(disconnected)?;
        rx.await.map_err(disconnected)?
    }
    /// Establish the connection and return its handshake result.
    pub async fn hello(&self) -> Result<HelloResult, Error> {
        Ok(serde_json::from_value(self.call(methods::HELLO, Value::Null).await?)?)
    }
    /// Invoke a method. Side effects are never retried after disconnection.
    pub async fn request<P: Serialize, R: DeserializeOwned>(&self, method: &str, params: &P) -> Result<R, Error> {
        let mut params = serde_json::to_value(params)?;
        if matches!(
            method,
            methods::THREAD_CREATE | methods::THREAD_SEND | methods::TURN_CANCEL | methods::PERMISSION_RESPOND
        ) && let Some(map) = params.as_object_mut()
            && !map.contains_key("command_id")
        {
            map.insert("command_id".into(), serde_json::to_value(CommandId::new())?);
        }
        Ok(serde_json::from_value(self.call(method, params).await?)?)
    }
    /// Invoke a side-effecting method with a generated ID, or reuse an explicit ID for a retry.
    /// Generate and retain an ID in advance if it must remain available after an error.
    pub async fn command<R: DeserializeOwned>(
        &self,
        method: &str,
        mut params: serde_json::Map<String, Value>,
        command_id: Option<CommandId>,
    ) -> Result<(CommandId, R), Error> {
        let id = command_id.unwrap_or_default();
        params.insert("command_id".into(), serde_json::to_value(id)?);
        Ok((id, self.request(method, &params).await?))
    }
    /// Generate an ID that can be retained for retries.
    pub fn command_id() -> CommandId {
        CommandId::new()
    }
    /// Subscribe on the shared connection. Dropping the stream permits a new subscription.
    pub async fn subscribe(&self, after: Option<u64>) -> Result<Subscription, Error> {
        let after = match after {
            Some(seq) if seq <= i64::MAX as u64 => seq,
            _ => {
                let status: regia_protocol::methods::DaemonStatus =
                    self.request(methods::DAEMON_STATUS, &serde_json::json!({})).await?;
                status.last_host_seq
            }
        };
        let cursor = Arc::new(AtomicU64::new(after));
        let queue = Arc::new(EventQueue {
            state: Mutex::new(QueueState::default()),
            notify: Notify::new(),
            max_events: self.inner.max_events,
            max_bytes: self.inner.max_bytes,
        });
        let (reply, result) = oneshot::channel();
        let sender = self.sender().await.clone();
        let stream = Subscription {
            queue: queue.clone(),
            cursor: cursor.clone(),
            _client: self.clone(),
            sender: sender.clone(),
        };
        sender
            .send(Action::Subscribe {
                queue: queue.clone(),
                cursor: cursor.clone(),
                reply,
            })
            .map_err(disconnected)?;
        result.await.map_err(disconnected)??;
        Ok(stream)
    }
}
/// Ordered event stream that resumes after disconnection or `lagged`.
pub struct Subscription {
    queue: Arc<EventQueue>,
    cursor: Arc<AtomicU64>,
    _client: Client,
    sender: mpsc::UnboundedSender<Action>,
}
impl Subscription {
    /// Receive the next event and advance the delivered cursor.
    pub async fn next(&mut self) -> Result<EventEnvelope, Error> {
        loop {
            let notified = self.queue.notify.notified();
            let resume = {
                let mut state = self.queue.state.lock().unwrap();
                if let Some((event, bytes)) = state.events.pop_front() {
                    state.bytes -= bytes;
                    if event.host_seq > self.cursor.load(Ordering::Acquire) {
                        self.cursor.store(event.host_seq, Ordering::Release);
                        return Ok(event);
                    }
                    continue;
                }
                if state.closed {
                    return Err(disconnected("subscription closed"));
                }
                std::mem::take(&mut state.overflow)
            };
            if resume {
                self._client.sender().await.send(Action::Resume).map_err(disconnected)?;
            }
            notified.await;
        }
    }
    /// Current queued event count and serialized byte usage.
    pub fn buffered_usage(&self) -> (usize, usize) {
        let state = self.queue.state.lock().unwrap();
        (state.events.len(), state.bytes)
    }
    /// Last event delivered, or the starting cursor.
    pub fn cursor(&self) -> Option<u64> {
        match self.cursor.load(Ordering::Acquire) {
            u64::MAX => None,
            n => Some(n),
        }
    }
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<(EventEnvelope, usize)>,
    bytes: usize,
    overflow: bool,
    closed: bool,
}
struct EventQueue {
    state: Mutex<QueueState>,
    notify: Notify,
    max_events: usize,
    max_bytes: usize,
}
impl EventQueue {
    fn push(&self, mut event: EventEnvelope, mut bytes: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        if state
            .events
            .back()
            .is_some_and(|(last, _)| event.host_seq <= last.host_seq)
        {
            return true;
        }
        if bytes > self.max_bytes {
            event.event.payload = regia_protocol::event::EventPayload::Error {
                code: "event_too_large".into(),
                detail: None,
            };
            event.event.truncated = Some(true);
            event.event.original_bytes = Some(bytes as u64);
            event.event.native_type = None;
            bytes = serde_json::to_vec(&event).map_or(usize::MAX, |value| value.len());
            debug_assert!(bytes <= self.max_bytes);
        }
        if state.events.len() >= self.max_events || state.bytes.saturating_add(bytes) > self.max_bytes {
            state.overflow = true;
            self.notify.notify_one();
            return false;
        }
        state.bytes += bytes;
        state.events.push_back((event, bytes));
        self.notify.notify_one();
        true
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.queue.state.lock().unwrap().closed = true;
        self.queue.notify.notify_one();
        let _ = self.sender.send(Action::Stop(self.queue.clone()));
    }
}

type Reply = oneshot::Sender<Result<Value, Error>>;
enum Action {
    Request {
        method: String,
        params: Value,
        reply: Reply,
    },
    Subscribe {
        queue: Arc<EventQueue>,
        cursor: Arc<AtomicU64>,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Resume,
    Stop(Arc<EventQueue>),
}
struct ActiveSubscription {
    queue: Arc<EventQueue>,
    cursor: Arc<AtomicU64>,
    generation: u64,
    previous_generation: u64,
    request_id: i64,
    paused: bool,
    deadline: Option<tokio::time::Instant>,
    replay_high: Option<u64>,
    received_seq: u64,
    confirmed_generation: Option<u64>,
}
enum Pending {
    Request(Reply),
    Subscribe(u64),
}
type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;
struct Connection {
    lines: Lines<BufReader<Reader>>,
    writer: Writer,
    _child: Option<Child>,
}
impl Connection {
    async fn open(transport: &Transport) -> Result<Self, Error> {
        let (reader, writer, child): (Reader, Writer, Option<Child>) = match transport {
            Transport::Unix(path) => {
                let stream = UnixStream::connect(path).await.map_err(disconnected)?;
                let (r, w) = stream.into_split();
                (Box::new(r), Box::new(w), None)
            }
            Transport::Stdio { program, args } => {
                let mut child = Command::new(program)
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(disconnected)?;
                let r = child
                    .stdout
                    .take()
                    .ok_or_else(|| Error::Disconnected("missing stdout".into()))?;
                let w = child
                    .stdin
                    .take()
                    .ok_or_else(|| Error::Disconnected("missing stdin".into()))?;
                (Box::new(r), Box::new(w), Some(child))
            }
        };
        Ok(Self {
            lines: BufReader::new(reader).lines(),
            writer,
            _child: child,
        })
    }
    async fn send(&mut self, id: i64, method: &str, params: &impl Serialize) -> Result<(), Error> {
        let mut line = serde_json::to_vec(&Request::new(RequestId::Num(id), method, params)?)?;
        line.push(b'\n');
        self.writer.write_all(&line).await.map_err(disconnected)
    }
    async fn next(&mut self) -> Result<Message, Error> {
        let line = self
            .lines
            .next_line()
            .await
            .map_err(disconnected)?
            .ok_or_else(|| Error::Disconnected("end of stream".into()))?;
        Ok(serde_json::from_str(&line)?)
    }
}
fn disconnected(error: impl std::fmt::Display) -> Error {
    Error::Disconnected(error.to_string())
}
async fn connect(transport: &Transport) -> Result<(Connection, HelloResult), Error> {
    let mut conn = Connection::open(transport).await?;
    conn.send(
        1,
        methods::HELLO,
        &HelloParams {
            protocol: ProtocolVersion::CURRENT,
            client_name: "regia-client".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
        },
    )
    .await?;
    loop {
        if let Message::Response(response) = conn.next().await?
            && response.id == RequestId::Num(1)
        {
            if let Some(error) = response.error {
                return Err(Error::Protocol(error.data));
            }
            let hello: HelloResult =
                serde_json::from_value(response.result.ok_or_else(|| disconnected("missing hello result"))?)?;
            if !hello.protocol.is_compatible_with(ProtocolVersion::CURRENT) || hello.protocol.minor < 2 {
                return Err(Error::Incompatible {
                    client: ProtocolVersion::CURRENT,
                    daemon: hello.protocol,
                });
            }
            return Ok((conn, hello));
        }
    }
}
async fn connect_interruptible(
    transport: &Transport,
    deadline: Duration,
    actions: &mut mpsc::UnboundedReceiver<Action>,
    queued: &mut VecDeque<Action>,
) -> Result<(Connection, HelloResult), Error> {
    let attempt = tokio::time::timeout(deadline, connect(transport));
    tokio::pin!(attempt);
    loop {
        tokio::select! {
            result = &mut attempt => return result.map_err(|_| disconnected("handshake timeout"))?,
            action = actions.recv() => match action {
                Some(Action::Stop(queue)) => { queued.push_back(Action::Stop(queue)); return Err(disconnected("subscription stopped")); },
                Some(action) => queued.push_back(action),
                None => return Err(disconnected("client dropped")),
            }
        }
    }
}
async fn run(
    transport: Transport,
    backoff: Backoff,
    handshake_timeout: Duration,
    subscribe_timeout: Duration,
    mut actions: mpsc::UnboundedReceiver<Action>,
) {
    let mut connection: Option<Connection> = None;
    let mut hello: Option<HelloResult> = None;
    let mut pending = HashMap::<i64, Pending>::new();
    let mut queued = VecDeque::new();
    let mut subscription: Option<ActiveSubscription> = None;
    let mut id = 1_i64;
    let mut last_generation = 0_u64;
    let mut delay = backoff.initial.min(backoff.maximum);
    loop {
        if connection.is_none()
            && subscription
                .as_ref()
                .is_some_and(|s| s.queue.state.lock().unwrap().closed)
        {
            subscription = None;
        }
        if connection.is_none() {
            if subscription.as_ref().is_some_and(|s| s.paused) {
                match actions.recv().await {
                    Some(Action::Resume) => {
                        if let Some(s) = subscription.as_mut() {
                            s.paused = false;
                        }
                    }
                    Some(Action::Stop(queue)) => {
                        if subscription.as_ref().is_some_and(|s| Arc::ptr_eq(&s.queue, &queue)) {
                            subscription = None;
                        }
                    }
                    Some(action) => reject(action, disconnected("subscription paused")),
                    None => break,
                }
                continue;
            }
            if subscription.is_none() {
                let Some(action) = (if let Some(action) = queued.pop_front() {
                    Some(action)
                } else {
                    actions.recv().await
                }) else {
                    break;
                };
                match connect_interruptible(&transport, handshake_timeout, &mut actions, &mut queued).await {
                    Ok((c, h)) => {
                        connection = Some(c);
                        hello = Some(h);
                        last_generation = 0;
                    }
                    Err(error) => {
                        reject(action, error);
                        for waiting in queued.drain(..) {
                            reject(waiting, disconnected("handshake failed"));
                        }
                        continue;
                    }
                }
                if handle(
                    action,
                    connection.as_mut().unwrap(),
                    hello.as_ref().unwrap(),
                    &mut pending,
                    &mut subscription,
                    &mut id,
                    &mut last_generation,
                    subscribe_timeout,
                )
                .await
                .is_err()
                {
                    connection = None;
                    fail_pending(&mut pending);
                }
                continue;
            }
            match connect_interruptible(&transport, handshake_timeout, &mut actions, &mut queued).await {
                Ok((mut c, h)) => {
                    id += 1;
                    let active = subscription.as_mut().unwrap();
                    active.generation = 0;
                    active.previous_generation = 0;
                    active.request_id = id;
                    active.deadline = Some(tokio::time::Instant::now() + subscribe_timeout);
                    active.replay_high = None;
                    active.confirmed_generation = None;
                    active.received_seq = active.cursor.load(Ordering::Acquire);
                    last_generation = 1;
                    let cursor = active.cursor.load(Ordering::Acquire);
                    let params = serde_json::json!({"after_host_seq": cursor});
                    if c.send(id, methods::EVENTS_SUBSCRIBE, &params).await.is_ok() {
                        pending.insert(id, Pending::Subscribe(id as u64));
                        connection = Some(c);
                        hello = Some(h);
                        delay = backoff.initial.min(backoff.maximum);
                        continue;
                    }
                }
                Err(Error::Protocol(_)) | Err(Error::Incompatible { .. }) => {
                    if let Some(s) = subscription.take() {
                        s.queue.state.lock().unwrap().closed = true;
                        s.queue.notify.notify_one();
                    }
                    continue;
                }
                Err(_) => {}
            }
            for waiting in queued.drain(..) {
                reject(waiting, disconnected("reconnecting"));
            }
            tokio::select! { _ = tokio::time::sleep(delay) => {}, action = actions.recv() => match action { Some(a) => reject(a, disconnected("reconnecting")), None => break } }
            delay = delay.saturating_mul(2).min(backoff.maximum);
            continue;
        }
        let c = connection.as_mut().unwrap();
        tokio::select! {
            action = async { if let Some(action) = queued.pop_front() { Some(action) } else { actions.recv().await } } => match action {
                Some(action) => { if handle(action, c, hello.as_ref().unwrap(), &mut pending, &mut subscription, &mut id, &mut last_generation, subscribe_timeout).await.is_err() { connection = None; fail_pending(&mut pending); } }
                None => break,
            },
            message = c.next() => match message {
                Ok(Message::Response(response)) => if let RequestId::Num(n) = response.id && let Some(p) = pending.remove(&n) {
                    match p {
                        Pending::Request(reply) => { let result = if let Some(error) = response.error { Err(Error::Protocol(error.data)) } else { response.result.ok_or_else(|| disconnected("missing result")) }; let _ = reply.send(result); }
                        Pending::Subscribe(request_id) => if let Some(s) = subscription.as_mut() && s.request_id == request_id as i64 {
                            if response.error.is_some() { s.queue.state.lock().unwrap().closed = true; s.queue.notify.notify_one(); subscription = None; }
                            else if let Some(value) = response.result {
                                match serde_json::from_value::<EventsSubscribeResult>(value) {
                                    Ok(result) => {
                                        if result.subscription_id <= s.previous_generation || (s.generation != s.previous_generation && result.subscription_id != s.generation) { connection = None; fail_pending(&mut pending); }
                                        else { s.generation = result.subscription_id; last_generation = result.subscription_id; s.confirmed_generation = Some(result.subscription_id); s.replay_high = Some(result.after_host_seq); s.deadline = (s.received_seq < result.after_host_seq).then(|| tokio::time::Instant::now() + subscribe_timeout); }
                                    }
                                    Err(_) => { connection = None; fail_pending(&mut pending); }
                                }
                            }
                        },
                    }
                },
                Ok(Message::Notification(n)) if n.method == methods::NOTIFY_EVENT => if let Some(s) = subscription.as_mut() {
                    let generation = n.params.get("subscription_id").and_then(Value::as_u64);
                    let bytes = serde_json::to_vec(&n.params).map_or(usize::MAX, |v| v.len());
                    if let (Some(generation), Ok(event)) = (generation, serde_json::from_value::<EventEnvelope>(n.params)) {
                        if generation > s.previous_generation && generation >= s.generation {
                            s.generation = generation; last_generation = generation;
                            if event.host_seq > s.received_seq { s.received_seq = event.host_seq; if let Some(high) = s.replay_high { s.deadline = (event.host_seq < high).then(|| tokio::time::Instant::now() + subscribe_timeout); } }
                            if event.host_seq > s.cursor.load(Ordering::Acquire) && !s.queue.push(event, bytes) { s.paused = true; connection = None; fail_pending(&mut pending); }
                        }
                    } else { connection = None; fail_pending(&mut pending); }
                },
                Ok(Message::Notification(n)) if n.method == methods::NOTIFY_LAGGED => if subscription.as_ref().is_some_and(|s| n.params.get("subscription_id").and_then(Value::as_u64).is_some_and(|id| id >= s.generation && id > s.previous_generation)) { connection = None; fail_pending(&mut pending); },
                Ok(Message::Notification(n)) if n.method == methods::NOTIFY_REPLAY_COMPLETE => if let Some(s) = subscription.as_mut() && s.confirmed_generation.is_some() && n.params.get("subscription_id").and_then(Value::as_u64) == s.confirmed_generation && s.confirmed_generation == Some(s.generation) { s.deadline = None; s.replay_high = None; },
                Ok(_) => {},
                Err(_) => { connection = None; fail_pending(&mut pending); }
            },
            _ = async { match subscription.as_ref().and_then(|s| s.deadline) { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await } } => { connection = None; fail_pending(&mut pending); }
        }
    }
    fail_pending(&mut pending);
    if let Some(s) = subscription {
        s.queue.state.lock().unwrap().closed = true;
        s.queue.notify.notify_one();
    }
}
fn reject(action: Action, error: Error) {
    match action {
        Action::Request { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        Action::Subscribe { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        Action::Resume => {}
        Action::Stop(_) => {}
    }
}
fn fail_pending(pending: &mut HashMap<i64, Pending>) {
    for (_, p) in pending.drain() {
        if let Pending::Request(reply) = p {
            let _ = reply.send(Err(disconnected("connection closed")));
        }
    }
}
#[allow(clippy::too_many_arguments)]
async fn handle(
    action: Action,
    conn: &mut Connection,
    hello: &HelloResult,
    pending: &mut HashMap<i64, Pending>,
    subscription: &mut Option<ActiveSubscription>,
    id: &mut i64,
    last_generation: &mut u64,
    subscribe_timeout: Duration,
) -> Result<(), Error> {
    match action {
        Action::Request { method, params, reply } => {
            if method == methods::HELLO {
                let _ = reply.send(serde_json::to_value(hello).map_err(Error::from));
                return Ok(());
            }
            *id += 1;
            if let Err(error) = conn.send(*id, &method, &params).await {
                let _ = reply.send(Err(error));
                return Err(disconnected("write failed"));
            }
            pending.insert(*id, Pending::Request(reply));
        }
        Action::Subscribe { queue, cursor, reply } => {
            if reply.is_closed() {
                return Ok(());
            }
            if subscription
                .as_ref()
                .is_some_and(|s| !s.queue.state.lock().unwrap().closed)
            {
                let _ = reply.send(Err(Error::SubscriptionActive));
                return Ok(());
            }
            let position = cursor.load(Ordering::Acquire);
            *id += 1;
            *subscription = Some(ActiveSubscription {
                queue,
                cursor,
                generation: *last_generation,
                previous_generation: *last_generation,
                request_id: *id,
                paused: false,
                deadline: Some(tokio::time::Instant::now() + subscribe_timeout),
                replay_high: None,
                received_seq: position,
                confirmed_generation: None,
            });
            if let Err(error) = conn
                .send(
                    *id,
                    methods::EVENTS_SUBSCRIBE,
                    &serde_json::json!({"after_host_seq": position}),
                )
                .await
            {
                let _ = reply.send(Err(error));
                return Err(disconnected("subscribe write failed"));
            }
            pending.insert(*id, Pending::Subscribe(*id as u64));
            *last_generation = last_generation.saturating_add(1);
            let _ = reply.send(Ok(()));
        }
        Action::Resume => {}
        Action::Stop(queue) => {
            if subscription.as_ref().is_some_and(|s| Arc::ptr_eq(&s.queue, &queue)) {
                let active = subscription.take().unwrap();
                *id += 1;
                conn.send(*id, methods::EVENTS_UNSUBSCRIBE, &serde_json::json!({"subscription_id": active.generation.max(active.previous_generation.saturating_add(1))})).await?;
            }
        }
    }
    Ok(())
}
