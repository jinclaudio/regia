//! Codex App Server 的 stdio JSON-RPC 传输。
//!
//! `codex app-server` 在 stdin/stdout 上收发按行分隔的 JSON-RPC 2.0。本模块负责：
//!
//! 1. 启动子进程（工作目录与环境变量仅作用于该进程）；
//! 2. 独立的写入任务：整帧写入 stdout 对应管道，**每次写入都有上限**（[`Connection::spawn`]
//!    的 `write_timeout`）；超时或出错即让连接进入统一失败收尾，并把失败原因投进同一条
//!    入站队列，写入任务随即退出，不再接受新帧；
//! 3. 读取任务：把 stdout 的**每一帧**（响应、通知、服务端请求）按到达顺序放进同一条
//!    入站队列；EOF 时追加一次 [`CodexIncoming::Closed`] 并结束队列；
//! 4. 关闭：先让写入任务结束（关闭 stdin），在有限时间内等待子进程退出，超时强杀。
//!
//! # 为什么只有一条队列
//!
//! 「stdout 关闭」「写失败」与普通帧一样都是**有序事件**：只有把它们按到达顺序投进同一条
//! 队列，消费方才不会抢在已排队的响应/通知之前提交失败。因此这里没有任何旁路信号
//! （watch/atomic 标志）能让消费方越过队列提前收尾。`Closed` 与 `Broken` 都是终态，
//! 先到者生效。

use crate::ProviderError;
use serde_json::{Value, json};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

/// 入站帧。`Closed` / `Broken` 是队列的两个终态，先到者生效。
#[derive(Debug)]
pub(crate) enum CodexIncoming {
    /// 服务端通知（没有 `id`）。
    Notification {
        method: String,
        params: Value,
        /// 完整原始帧（含 RPC 信封），作为统一事件的来源。
        raw: Value,
    },
    /// 服务端发起的请求（有 `id` 与 `method`），例如审批。
    Request {
        id: Value,
        method: String,
        params: Value,
        raw: Value,
    },
    /// 对我们请求的响应。由会话任务按 `id` 关联，因此必须与其它帧同序处理。
    Response {
        id: Value,
        result: Option<Value>,
        error: Option<Value>,
        raw: Value,
    },
    /// stdout 已结束：子进程退出（或崩溃）。
    Closed,
    /// 写入失败（含超时）：连接已不可用，原因即此。
    Broken { reason: String },
}

impl CodexIncoming {
    /// 完整原始帧（诊断与统一事件来源）。
    pub(crate) fn raw(&self) -> Option<&Value> {
        match self {
            CodexIncoming::Notification { raw, .. }
            | CodexIncoming::Request { raw, .. }
            | CodexIncoming::Response { raw, .. } => Some(raw),
            CodexIncoming::Closed | CodexIncoming::Broken { .. } => None,
        }
    }

    /// 是否是队列终态（此后不会再有帧）。
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(self, CodexIncoming::Closed | CodexIncoming::Broken { .. })
    }
}

/// A reservation follows a frame through the native queue and the pump buffer.
#[derive(Debug)]
pub(crate) struct QueuedFrame {
    frame: CodexIncoming,
    reservation: Option<FrameReservation>,
}

impl QueuedFrame {
    fn terminal(frame: CodexIncoming) -> Self {
        Self {
            frame,
            reservation: None,
        }
    }

    pub(crate) fn into_frame(self) -> CodexIncoming {
        let Self { frame, reservation } = self;
        drop(reservation);
        frame
    }
}

impl std::ops::Deref for QueuedFrame {
    type Target = CodexIncoming;
    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

#[derive(Debug, Default)]
struct FrameBudgetState {
    items: usize,
    bytes: usize,
    channel: Option<crate::stream::EventChannel>,
    overflowed: bool,
}

#[derive(Debug)]
struct FrameReservation {
    state: Arc<std::sync::Mutex<FrameBudgetState>>,
    bytes: usize,
}

impl Drop for FrameReservation {
    fn drop(&mut self) {
        let mut state = self.state.lock().expect("frame budget poisoned");
        state.items -= 1;
        state.bytes -= self.bytes;
    }
}

fn reserve_frame(
    state: &Arc<std::sync::Mutex<FrameBudgetState>>,
    frame: CodexIncoming,
    bytes: usize,
) -> Option<QueuedFrame> {
    let mut budget = state.lock().expect("frame budget poisoned");
    let (items, max_bytes) = budget
        .channel
        .as_ref()
        .map_or((4096, 16 * 1024 * 1024), |channel| channel.limits());
    if budget.items >= items || budget.bytes.saturating_add(bytes) > max_bytes {
        if let Some(channel) = &budget.channel {
            channel.report_overflow(None);
        }
        return None;
    }
    budget.items += 1;
    budget.bytes += bytes;
    drop(budget);
    Some(QueuedFrame {
        frame,
        reservation: Some(FrameReservation {
            state: state.clone(),
            bytes,
        }),
    })
}

/// JSON-RPC 错误（响应里的 `error` 对象）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub(crate) fn from_value(value: &Value) -> Self {
        Self {
            code: value.get("code").and_then(Value::as_i64).unwrap_or(-32603),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned(),
        }
    }

    /// Codex 在「回合已经结束」时返回 `-32600` + `no active turn`。
    pub(crate) fn is_no_active_turn(&self) -> bool {
        self.code == -32600 && self.message.contains("no active turn")
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "codex rpc error {}: {}", self.code, self.message)
    }
}

impl From<RpcError> for ProviderError {
    fn from(err: RpcError) -> Self {
        ProviderError::Internal {
            detail: err.to_string(),
        }
    }
}

/// 写入任务的一个工作项。
enum WriteItem {
    Frame(Value, Option<oneshot::Sender<Result<(), String>>>),
    /// 关闭 stdin：写入任务退出，子进程随之看到 EOF。
    Close,
}

/// 与一个 `codex app-server` 子进程的连接。
pub(crate) struct Connection {
    writer: mpsc::UnboundedSender<WriteItem>,
    budget: Arc<std::sync::Mutex<FrameBudgetState>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicI64,
    /// 写入失败或子进程退出后的原因（诊断用；收尾由入站队列的终态驱动）。
    failure: Arc<std::sync::Mutex<Option<String>>>,
    pid: u32,
    group: crate::process::ProcessGroup,
    registry: std::sync::Weak<crate::process::ProcessRegistry>,
    registration_token: u64,
}

/// 全局进程内编号，仅用于诊断日志区分多个连接。
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("pid", &self.pid)
            .field("failure", &self.failure.lock().ok().and_then(|f| f.clone()))
            .finish()
    }
}

impl Connection {
    /// 启动 `codex app-server`，返回连接与入站队列。
    ///
    /// `program` 是 codex 可执行文件；`args` 是插在程序名之后、`app-server` 之前的参数
    /// （测试用脚本入口）；`cwd` 与 `env` 只作用于该子进程；`write_timeout` 是**单帧**
    /// 写入的上限。
    pub(crate) fn spawn(
        program: &str,
        args: &[String],
        cwd: &std::path::Path,
        env: &[(String, String)],
        write_timeout: Duration,
        registry: std::sync::Weak<crate::process::ProcessRegistry>,
        registration_token: u64,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<QueuedFrame>), ProviderError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .arg("app-server")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|err| ProviderError::Unavailable {
            detail: format!("failed to start `{program} app-server`: {err}"),
        })?;
        let pid = child.id().unwrap_or_default();
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        // stderr 只用于诊断：持续读走，避免管道写满阻塞子进程。
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(_line)) = lines.next_line().await {
                // 不写日志（可能含账号信息）；保持管道畅通即可。
            }
        });

        let (tx, rx) = mpsc::unbounded_channel();
        let budget = Arc::new(std::sync::Mutex::new(FrameBudgetState::default()));
        let connection_id = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
        let failure = Arc::new(std::sync::Mutex::new(None::<String>));
        // stdout 已结束：写入任务不再追加 `Broken`，保证 `Closed` 是队尾。
        let stdout_closed = Arc::new(AtomicBool::new(false));

        // 写入任务：整帧写入（有上限）+ 回执。失败后把原因投进入站队列并退出。
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<WriteItem>();
        let writer_queue = tx.clone();
        let writer_failure = failure.clone();
        let writer_stdout_closed = stdout_closed.clone();
        tokio::spawn(async move {
            let mut stdin: Option<ChildStdin> = Some(stdin);
            while let Some(item) = write_rx.recv().await {
                match item {
                    WriteItem::Close => break,
                    WriteItem::Frame(frame, ack) => {
                        let Some(sink) = stdin.as_mut() else {
                            let _ = ack.map(|ack| ack.send(Err("codex app-server stdin closed".to_owned())));
                            continue;
                        };
                        let result = write_frame(sink, &frame, write_timeout).await;
                        match result {
                            Ok(()) => {
                                let _ = ack.map(|ack| ack.send(Ok(())));
                            }
                            Err(message) => {
                                if let Ok(mut slot) = writer_failure.lock() {
                                    slot.get_or_insert(message.clone());
                                }
                                let _ = ack.map(|ack| ack.send(Err(message.clone())));
                                // 管道已坏：不再接受新帧，并把失败作为队尾事件投递。
                                stdin = None;
                                if !writer_stdout_closed.load(Ordering::Acquire) {
                                    let _ = writer_queue
                                        .send(QueuedFrame::terminal(CodexIncoming::Broken { reason: message }));
                                }
                                break;
                            }
                        }
                    }
                }
            }
            // 关闭 stdin：子进程看到 EOF 后自行退出。
            drop(stdin.take());
        });

        // 读取任务：每一帧都进入同一条有序队列。
        let reader_tx = tx;
        let reader_failure = failure.clone();
        let reader_stdout_closed = stdout_closed;
        let reader_budget = budget.clone();
        tokio::spawn(async move {
            read_loop(stdout, reader_tx.clone(), pid, reader_budget).await;
            reader_stdout_closed.store(true, Ordering::Release);
            if let Ok(mut slot) = reader_failure.lock() {
                slot.get_or_insert(format!("codex app-server (connection {connection_id}) exited"));
            }
            let _ = reader_tx.send(QueuedFrame::terminal(CodexIncoming::Closed));
        });

        let connection = Arc::new(Self {
            writer: write_tx,
            budget,
            child: Mutex::new(Some(child)),
            next_id: AtomicI64::new(1),
            failure,
            pid,
            group: crate::process::ProcessGroup::new(pid),
            registry,
            registration_token,
        });
        Ok((connection, rx))
    }

    pub(crate) fn attach_channel(&self, channel: crate::stream::EventChannel) {
        let mut budget = self.budget.lock().expect("frame budget poisoned");
        if budget.overflowed {
            channel.report_overflow(None);
        }
        budget.channel = Some(channel);
    }

    pub(crate) fn detach_channel(&self) {
        self.budget.lock().expect("frame budget poisoned").channel = None;
    }

    pub(crate) fn check_budget(&self, limits: (usize, usize)) {
        let mut budget = self.budget.lock().expect("frame budget poisoned");
        if budget.items > limits.0 || budget.bytes > limits.1 {
            budget.overflowed = true;
            if let Some(channel) = &budget.channel {
                channel.report_overflow(None);
            }
        }
    }

    /// 子进程 pid（诊断用）。
    #[allow(dead_code)]
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// 分配一个 JSON-RPC 请求 id（进程内单调递增）。
    pub(crate) fn allocate_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 写入一帧并等待写入完成（成功/失败都返回）。只在会话任务启动前使用。
    pub(crate) async fn write_frame(&self, frame: Value) -> Result<(), ProviderError> {
        let (tx, rx) = oneshot::channel();
        if self.writer.send(WriteItem::Frame(frame, Some(tx))).is_err() {
            return Err(ProviderError::Unavailable {
                detail: "codex app-server is no longer running".to_owned(),
            });
        }
        match rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(ProviderError::Unavailable { detail: message }),
            Err(_) => Err(ProviderError::Unavailable {
                detail: "codex app-server write task stopped".to_owned(),
            }),
        }
    }

    /// 入队一帧并返回写入回执，但**不等待**：调用方（会话任务）不会阻塞在写上。
    ///
    /// 入队发生在调用方的关键路径上，因此这一帧与后续入队帧的相对顺序是确定的；
    /// 只有 `await` 回执才是异步的。
    pub(crate) fn enqueue_frame_with_ack(&self, frame: Value) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        if self.writer.send(WriteItem::Frame(frame, Some(tx))).is_err() {
            // 写入任务已退出：立刻给出一个同样形状的失败回执。
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Err("codex app-server is no longer running".to_owned()));
            return rx;
        }
        rx
    }

    /// 写入一帧但不等待回执；失败通过入站队列的 [`CodexIncoming::Broken`] 观察到。
    pub(crate) fn enqueue_frame(&self, frame: Value) {
        let _ = self.writer.send(WriteItem::Frame(frame, None));
    }

    /// 构造一个请求帧。
    pub(crate) fn request_frame(&self, method: &str, id: i64, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    /// 终止子进程并等待其退出。幂等，等待有上限（超时强杀）。
    pub(crate) async fn shutdown(&self) {
        let _ = self.reap(false).await;
    }

    /// Wait for actual reaping. Concurrent callers serialize on the same child.
    pub(crate) async fn reap(&self, _force: bool) -> Result<(), ProviderError> {
        let _ = self.writer.send(WriteItem::Close);
        let mut slot = self.child.lock().await;
        let Some(child) = slot.as_mut() else {
            return Ok(());
        };
        crate::process::terminate(child, self.pid, &self.group).await?;
        *slot = None;
        if let Some(registry) = self.registry.upgrade() {
            registry.remove(self.pid, self.registration_token);
        }
        Ok(())
    }

    pub(crate) async fn force_terminate(&self) -> Result<(), ProviderError> {
        self.group.kill()?;
        self.reap(true).await
    }

    /// 不等待地强杀（崩溃模拟或收尾）。
    pub(crate) async fn kill(&self) {
        let _ = self.reap(true).await;
    }
}

/// 写入一整帧，整帧写入（含 flush）不得超过 `limit`。
///
/// 超时与出错都让连接进入统一失败收尾：部分写入的行会污染协议流，不能重试也不能忽略。
async fn write_frame(stdin: &mut ChildStdin, frame: &Value, limit: Duration) -> Result<(), String> {
    if std::env::var_os("REGIA_CODEX_TRACE").is_some() {
        eprintln!("[codex->] {frame}");
    }
    let mut line = serde_json::to_vec(frame).map_err(|err| err.to_string())?;
    line.push(b'\n');
    let write = async {
        stdin
            .write_all(&line)
            .await
            .map_err(|err| format!("write to codex app-server failed: {err}"))?;
        stdin
            .flush()
            .await
            .map_err(|err| format!("flush to codex app-server failed: {err}"))
    };
    match tokio::time::timeout(limit, write).await {
        Ok(result) => result,
        Err(_) => Err(format!("write to codex app-server did not complete within {limit:?}")),
    }
}

async fn read_loop(
    stdout: tokio::process::ChildStdout,
    tx: mpsc::UnboundedSender<QueuedFrame>,
    pid: u32,
    budget: Arc<std::sync::Mutex<FrameBudgetState>>,
) {
    let mut lines = BufReader::new(stdout).lines();
    let mut deadline = None;
    loop {
        let line = if let Some(deadline) = deadline {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            match tokio::time::timeout_at(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(50)),
                lines.next_line(),
            )
            .await
            {
                Ok(Ok(Some(line))) => line,
                _ => break,
            }
        } else {
            tokio::select! {
                line = lines.next_line() => match line { Ok(Some(line)) => line, _ => break },
                _ = crate::process::leader_exited(pid) => { deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2)); continue; }
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<Value>(line) else {
            // 非 JSON 行（诊断输出）：忽略，不中断会话。
            continue;
        };
        if std::env::var_os("REGIA_CODEX_TRACE").is_some() {
            eprintln!("[codex<-] {}", line);
        }
        let Some(frame) = reserve_frame(&budget, classify(raw), line.len()) else {
            let _ = tx.send(QueuedFrame::terminal(CodexIncoming::Broken {
                reason: "codex incoming frame budget exceeded".to_owned(),
            }));
            return;
        };
        if tx.send(frame).is_err() {
            // 会话任务已丢弃接收端：停止读取，进程由连接关闭流程处理。
            return;
        }
    }
}

pub(crate) fn classify(raw: Value) -> CodexIncoming {
    let method = raw.get("method").and_then(Value::as_str).map(str::to_owned);
    let id = raw.get("id").cloned();
    match (method, id) {
        // 服务端发起的请求：有 id 与 method。
        (Some(method), Some(id)) => CodexIncoming::Request {
            id,
            method,
            params: raw.get("params").cloned().unwrap_or(Value::Null),
            raw,
        },
        // 通知：只有 method。
        (Some(method), None) => CodexIncoming::Notification {
            method,
            params: raw.get("params").cloned().unwrap_or(Value::Null),
            raw,
        },
        // 响应：只有 id（加 result 或 error）。
        (None, Some(id)) => CodexIncoming::Response {
            id,
            result: raw.get("result").cloned(),
            error: raw.get("error").cloned(),
            raw,
        },
        // 既无 method 又无 id：坏帧，作为通知交上去（会被映射为原生帧）。
        (None, None) => CodexIncoming::Notification {
            method: String::new(),
            params: Value::Null,
            raw,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_share_count_and_bytes_until_consumed() {
        let state = Arc::new(std::sync::Mutex::new(FrameBudgetState::default()));
        let (channel, stream) = crate::stream::EventChannel::pair_with_limits(2, 10);
        state.lock().unwrap().channel = Some(channel);
        let frame = || classify(json!({"method": "test"}));
        let first = reserve_frame(&state, frame(), 6).unwrap();
        let second = reserve_frame(&state, frame(), 4).unwrap();
        let mut pump_buffer = std::collections::VecDeque::new();
        pump_buffer.push_back(first);
        assert!(reserve_frame(&state, frame(), 1).is_none());
        assert!(stream.control().is_close_requested());
        drop(second);
        drop(pump_buffer);
        let budget = state.lock().unwrap();
        assert_eq!((budget.items, budget.bytes), (0, 0));
    }

    #[test]
    fn byte_budget_detects_overflow_before_item_budget() {
        let state = Arc::new(std::sync::Mutex::new(FrameBudgetState::default()));
        let (channel, _stream) = crate::stream::EventChannel::pair_with_limits(10, 5);
        state.lock().unwrap().channel = Some(channel);
        let frame = || classify(json!({"method": "test"}));
        let _held = reserve_frame(&state, frame(), 4).unwrap();
        assert!(reserve_frame(&state, frame(), 2).is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn concurrent_shutdown_and_force_reap_wait_for_scripted_child() {
        let script = "import json,signal\nsignal.signal(signal.SIGTERM,signal.SIG_IGN)\nprint(json.dumps({'jsonrpc':'2.0','method':'ready','params':{}}),flush=True)\nwhile True: signal.pause()";
        let args = vec!["-c".to_owned(), script.to_owned()];
        let (connection, mut events) = Connection::spawn(
            "python3",
            &args,
            std::path::Path::new("/"),
            &[],
            Duration::from_secs(2),
            std::sync::Weak::new(),
            0,
        )
        .unwrap();
        let pid = connection.pid();
        let ready = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(*ready, CodexIncoming::Notification { .. }));
        let shutdown = connection.shutdown();
        let force = connection.reap(true);
        let (_, result) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(shutdown, force) })
            .await
            .unwrap();
        result.unwrap();
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "child was not reaped"
        );
    }

    #[test]
    fn classifies_frames() {
        assert!(matches!(
            classify(json!({"jsonrpc":"2.0","id":3,"method":"turn/start","params":{}})),
            CodexIncoming::Request { .. }
        ));
        assert!(matches!(
            classify(json!({"jsonrpc":"2.0","method":"turn/started","params":{}})),
            CodexIncoming::Notification { .. }
        ));
        assert!(matches!(
            classify(json!({"jsonrpc":"2.0","id":3,"result":{}})),
            CodexIncoming::Response { .. }
        ));
    }

    #[test]
    fn rpc_error_detects_no_active_turn() {
        let err = RpcError::from_value(&json!({"code":-32600,"message":"no active turn to steer"}));
        assert!(err.is_no_active_turn());
        assert!(!RpcError::from_value(&json!({"code":-32600,"message":"other"})).is_no_active_turn());
    }

    #[test]
    fn raw_frame_keeps_rpc_envelope() {
        let raw = json!({"jsonrpc":"2.0","id":3,"result":{"turn":{"id":"t"}}});
        match classify(raw.clone()) {
            CodexIncoming::Response { raw: kept, .. } => assert_eq!(kept, raw),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn terminal_frames_are_recognised() {
        assert!(CodexIncoming::Closed.is_terminal());
        assert!(
            CodexIncoming::Broken {
                reason: "write timed out".to_owned()
            }
            .is_terminal()
        );
        assert!(!classify(json!({"jsonrpc":"2.0","method":"warning","params":{}})).is_terminal());
    }
}
