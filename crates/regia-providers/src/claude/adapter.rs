//! Claude Code Adapter：长驻 `stream-json` 进程 + SDK 控制协议。
//!
//! 启动命令（实测 Claude Code 2.1.335，见 design.md D5 的实测结论）：
//!
//! ```text
//! claude -p --input-format stream-json --output-format stream-json --verbose
//!        --include-partial-messages --permission-prompt-tool stdio
//! ```
//!
//! ## 两个后台任务，一个有序出口
//!
//! - **读任务**解析 stdout，把每帧交给 [`Translator`]，再把产物（事件 / 控制帧）**全部**入队
//!   给泵任务。它从不直接写 [`EventChannel`]。
//! - **泵任务**是唯一的事件出口，也是唯一的 stdin 写者。它按入队顺序处理：事件转交
//!   [`EventChannel`]，控制帧写入 stdin，写成功后立刻转发该帧附带的事件
//!   （`on_success`）。因此 `PermissionResolved` 一定先于同一回合的 `TurnEnd`，写入失败时
//!   对应的 `PermissionResolved` 也不会被宣布。
//!
//! ## 原子提交
//!
//! 回合登记、取消登记与入队都在**同一把锁**内完成（入队是非阻塞的 unbounded `send`）。
//! 因此 interrupt 帧只能指向校验时的那个回合，下一回合的用户帧也绝不会插到上一回合的
//! 中断帧之前。
//!
//! ## 取消 = 请求 + 确认
//!
//! `cancel_turn` 先写 interrupt，再等待该回合的 `result` 提交 `Cancelled`。只有确认之后才
//! 返回 `Ok`；确认前进程退出则返回结构化错误，事件是 `Error(agent_crashed)` +
//! `TurnEnd{Failed}`。等待有上限（[`CANCEL_CONFIRM_TIMEOUT`]），超时按崩溃处理并结束进程。
//!
//! ## 统一收尾
//!
//! 任何 stdin 写失败、读 EOF 或读错误都走同一个收尾：标记会话不可用、请求关闭、读任务回收
//! 子进程，由 [`Translator::on_eof`] 补发该回合的 `Error` 与唯一 `TurnEnd{Failed}`，然后
//! 泵任务释放发送端，消费者在终止事件之后读到 EOF。写失败由**泵任务自己**触发收尾
//! （`control.request_close()`），不依赖回执通道是否还有人接收：调用方丢弃 future 后，
//! 回合仍会以 `Failed` 结束而不是挂住。
//!
//! ## 取消终态
//!
//! `cancel_turn` 只在确认「interrupt 回执 + 中断结果」后返回 `Ok`。若该回合在回执前已以
//! 自然完成/普通错误结束，返回 `TurnNotRunning`；`Cancelled` 与 `Ok` 严格对应。
//!
//! 状态锁用 `std::sync::Mutex`，只包住纯内存转换；所有 stdin 写入都经泵任务，
//! 因此任何 `Send` future 都不会跨 `await` 持有锁。

use crate::claude::translate::{CancelStatus, Output, Translator, user_frame};
use crate::claude::wire::PROVIDER_ID;
use crate::event::AdapterEvent;
use crate::session::SessionDriver;
use crate::stream::{EventChannel, StreamControl};
use crate::{Capabilities, Capability, ProviderAdapter, ProviderError, Session, SessionContext, TurnInput};
use async_trait::async_trait;
use regia_protocol::event::PermissionDecision;
use regia_protocol::ids::{NativeSessionId, PermissionRequestId, TurnId};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, watch};

/// 等待 stdin 写入回执的上限：泵任务卡住时不能无限挂起调用方。
const WRITE_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// 等待 CLI 确认取消的上限，超过即按崩溃处理。
const CANCEL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);

/// 回合 `result` 已到、interrupt 回执仍未到的上限。
///
/// 超过后不再猜测终态：发出会话级 `Error{interrupt_unacknowledged}` 并关闭进程，
/// 消费者随后读到 EOF（该回合的 `TurnEnd` 早已按真实 result 发出，不会重复）。
const INTERRUPT_RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Adapter 配置。
#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    program: PathBuf,
    /// 追加到命令行的参数（例如 `--model haiku`），live 测试与调试用。
    extra_args: Vec<String>,
    /// 是否启用控制协议权限通路（`--permission-prompt-tool stdio`）。
    permission_channel: bool,
    /// `probe()` 的超时。
    probe_timeout: Duration,
    /// 回合 `result` 已到、interrupt 回执仍未到的上限（默认 [`INTERRUPT_RECEIPT_TIMEOUT`]）。
    receipt_timeout: Duration,
    processes: Arc<crate::process::ProcessRegistry>,
    model_cache: Arc<tokio::sync::OnceCell<Vec<regia_protocol::methods::ProviderModel>>>,
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeAdapter {
    /// 使用 `PATH` 中的 `claude`。
    pub fn new() -> Self {
        Self {
            program: PathBuf::from("claude"),
            extra_args: Vec::new(),
            permission_channel: true,
            probe_timeout: Duration::from_secs(20),
            receipt_timeout: INTERRUPT_RECEIPT_TIMEOUT,
            processes: Arc::default(),
            model_cache: Arc::default(),
        }
    }

    /// 指定 CLI 路径（live 测试与自定义安装）。
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Self::new()
        }
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args.extend(args.into_iter().map(Into::into));
        self
    }

    /// 关闭控制协议权限通路时，能力声明同步去掉 `permission_requests`。
    pub fn with_permission_channel(mut self, enabled: bool) -> Self {
        self.permission_channel = enabled;
        self
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    /// 覆盖「待回执」上限（测试用；生产值见 [`INTERRUPT_RECEIPT_TIMEOUT`]）。
    pub fn with_receipt_timeout(mut self, timeout: Duration) -> Self {
        self.receipt_timeout = timeout;
        self
    }

    async fn discover_models(&self) -> Option<Vec<regia_protocol::methods::ProviderModel>> {
        let discover = async {
            let mut command = Command::new(&self.program);
            command
                .args(&self.extra_args)
                .args([
                    "-p",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--no-session-persistence",
                    "--disable-slash-commands",
                    "--settings",
                    r#"{"disableAllHooks":true}"#,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = command.spawn().ok()?;
            let mut input = child.stdin.take()?;
            input.write_all(b"{\"type\":\"control_request\",\"request_id\":\"regia-models\",\"request\":{\"subtype\":\"initialize\"}}\n").await.ok()?;
            drop(input);
            let output = child.wait_with_output().await.ok()?;
            if !output.status.success() {
                return None;
            }
            for line in output.stdout.split(|byte| *byte == b'\n') {
                let Ok(frame) = serde_json::from_slice::<Value>(line) else {
                    continue;
                };
                if frame.pointer("/response/request_id").and_then(Value::as_str) != Some("regia-models") {
                    continue;
                }
                let models = parse_claude_models(frame.pointer("/response/response/models")?);
                return (!models.is_empty()).then_some(models);
            }
            None
        };
        tokio::time::timeout(self.probe_timeout, discover).await.ok().flatten()
    }

    fn session_capabilities(&self) -> Capabilities {
        let capabilities = Translator::capabilities();
        if self.permission_channel {
            capabilities
        } else {
            Capabilities::new(
                capabilities
                    .iter()
                    .filter(|capability| *capability != Capability::PermissionRequests),
            )
        }
    }

    fn command(&self, ctx: &SessionContext) -> Command {
        let mut command = Command::new(&self.program);
        command.current_dir(&ctx.cwd);
        // 配置的前置参数紧跟程序名：既可给 `claude` 设 `--model`，也可把测试入口
        // （`sh -c 'exec python3 …'`）包在 claude 参数之前。
        for arg in &self.extra_args {
            command.arg(arg);
        }
        command
            .arg("-p")
            .arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--verbose")
            .arg("--include-partial-messages");
        if self.permission_channel {
            // 唯一选定的权限通路：SDK 控制协议的 can_use_tool。
            command.arg("--permission-prompt-tool").arg("stdio");
        }
        if let Some(mode) = &ctx.permission_mode
            && mode != "default"
        {
            command.arg("--permission-mode").arg(mode);
        }
        if let Some(model) = &ctx.model {
            command.arg("--model").arg(model);
        }
        if let Some(effort) = &ctx.effort {
            command.arg("--effort").arg(effort);
        }
        if let Some(resume) = &ctx.resume {
            command.arg("--resume").arg(&resume.0);
        }
        for (key, value) in &ctx.env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    async fn open(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        if !ctx.cwd.is_dir() {
            return Err(ProviderError::unavailable(format!(
                "cwd is not a directory: {}",
                ctx.cwd.display()
            )));
        }
        self.processes.spawn(|registration_token| {
            let mut command = self.command(&ctx);
            let mut child = command
                .spawn()
                .map_err(|error| ProviderError::unavailable(format!("cannot start claude: {error}")))?;
            let pgid = child
                .id()
                .ok_or_else(|| ProviderError::internal("claude child has no pid"))?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| ProviderError::internal("claude stdin is not piped"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ProviderError::internal("claude stdout is not piped"))?;
            let stderr = child.stderr.take();

            let (channel, stream) = EventChannel::pair();
            let control = stream.control();
            let (writer_tx, writer_rx) = mpsc::unbounded_channel::<WriterItem>();
            let (done_tx, done_rx) = watch::channel(false);
            let group = Arc::new(crate::process::ProcessGroup::new(pgid));
            let (seq_tx, seq_rx) = watch::channel(0u64);
            let translator = match &ctx.resume {
                Some(id) => Translator::resumed(id.clone()),
                None => Translator::new(),
            };
            let shared = Arc::new(Mutex::new(DriverState {
                translator,
                capabilities: self.session_capabilities(),
                stopped: false,
                unwind_deadline: None,
                receipt_timeout: self.receipt_timeout,
            }));

            let pump = tokio::spawn(pump_loop(stdin, writer_rx, channel, control.clone(), done_rx.clone()));
            let reader = tokio::spawn(read_loop(ReaderHandles {
                stdout: BufReader::new(stdout),
                stderr,
                child,
                pgid,
                group: group.clone(),
                shared: shared.clone(),
                control: control.clone(),
                writer: writer_tx.clone(),
                done: done_tx,
                state_seq: seq_tx.clone(),
                registry: Arc::downgrade(&self.processes),
                registration_token,
            }));

            let driver = Arc::new(ClaudeSession {
                shared,
                group: group.clone(),
                reaped: done_rx.clone(),
                control: control.clone(),
                worker: Mutex::new(Some(reader)),
                writer: Mutex::new(Some(pump)),
                writer_tx,
                state_seq: seq_rx,
                program: self.program.clone(),
            });
            let cleanup_group = group.clone();
            let cleanup_done = done_rx.clone();
            let cleanup = Arc::new(move || {
                let group = cleanup_group.clone();
                let mut done = cleanup_done.clone();
                Box::pin(async move {
                    let _ = group.kill();
                    while !*done.borrow_and_update() {
                        if done.changed().await.is_err() {
                            break;
                        }
                    }
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            });
            Ok((
                pgid,
                cleanup,
                Session::new(driver, stream.with_provider(PROVIDER_ID), ctx.cwd),
            ))
        })
    }
}

#[async_trait]
impl ProviderAdapter for ClaudeAdapter {
    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn capabilities(&self) -> Capabilities {
        self.session_capabilities()
    }

    async fn models(&self) -> Vec<regia_protocol::methods::ProviderModel> {
        self.model_cache
            .get_or_init(|| async { self.discover_models().await.unwrap_or_else(fallback_models) })
            .await
            .clone()
    }

    async fn start_session(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        self.open(ctx).await
    }

    async fn resume_session(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        if ctx.resume.is_none() {
            return Err(crate::adapter::missing_resume_id());
        }
        self.open(ctx).await
    }

    async fn shutdown(&self) {
        self.processes.shutdown().await;
    }

    async fn probe(&self) -> Result<Option<String>, ProviderError> {
        let output = tokio::time::timeout(
            self.probe_timeout,
            Command::new(&self.program).arg("--version").output(),
        )
        .await
        .map_err(|_| ProviderError::unavailable("claude --version timed out"))?
        .map_err(|error| ProviderError::unavailable(format!("cannot run claude: {error}")))?;
        if !output.status.success() {
            return Err(ProviderError::unavailable(format!(
                "claude --version failed with {}",
                output.status
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let version = stdout.lines().next().unwrap_or_default().trim().to_owned();
        Ok(Some(version))
    }
}

fn fallback_models() -> Vec<regia_protocol::methods::ProviderModel> {
    [
        ("claude-opus-5-5", "Opus 5.5"),
        ("claude-fable-5-2", "Fable 5.2"),
        ("claude-sonnet-5-5", "Sonnet 5.5"),
        ("claude-haiku-5-5", "Haiku 5.5"),
    ]
    .into_iter()
    .map(|(id, name)| regia_protocol::methods::ProviderModel {
        id: id.into(),
        display_name: Some(name.into()),
        is_default: false,
        hidden: false,
        efforts: ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        default_effort: None,
    })
    .collect()
}

fn parse_claude_models(value: &Value) -> Vec<regia_protocol::methods::ProviderModel> {
    let mut models = Vec::new();
    for entry in value.as_array().into_iter().flatten() {
        let Some(alias) = entry.get("value").and_then(Value::as_str) else {
            continue;
        };
        if alias == "default" {
            continue;
        }
        let Some(resolved) = entry
            .get("resolvedModel")
            .and_then(Value::as_str)
            .or_else(|| alias.starts_with("claude-").then_some(alias))
        else {
            continue;
        };
        let long_context = alias.contains("[1m]")
            || resolved.contains("[1m]")
            || entry
                .get("displayName")
                .and_then(Value::as_str)
                .is_some_and(|name| name.contains("[1m]"));
        let suffix = if long_context && !resolved.contains("[1m]") {
            "[1m]"
        } else {
            ""
        };
        let id = format!("{resolved}{suffix}");
        if models
            .iter()
            .any(|model: &regia_protocol::methods::ProviderModel| model.id == id)
        {
            continue;
        }
        let name = entry.get("displayName").and_then(Value::as_str).unwrap_or(alias);
        let parts: Vec<_> = resolved.trim_end_matches("[1m]").split('-').collect();
        let version = parts
            .windows(2)
            .find(|pair| {
                pair.iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            })
            .map(|pair| format!("{}.{}", pair[0], pair[1]));
        let mut display = name.to_owned();
        if let Some(version) = version
            && !display.contains(&version)
        {
            display.push(' ');
            display.push_str(&version);
        }
        if long_context && !display.contains("[1m]") {
            display.push_str(" [1m]");
        }
        models.push(regia_protocol::methods::ProviderModel {
            id,
            display_name: Some(display),
            is_default: false,
            hidden: false,
            efforts: entry
                .get("supportedEffortLevels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            default_effort: None,
        });
    }
    if let Some(position) = models
        .iter()
        .position(|model| model.id.starts_with("claude-fable-") && model.id.ends_with("[1m]"))
        && !models
            .iter()
            .any(|model| model.id.starts_with("claude-fable-") && !model.id.ends_with("[1m]"))
        && let Some(fallback) = fallback_models()
            .into_iter()
            .find(|model| model.id == "claude-fable-5-2")
    {
        models.insert(position, fallback);
    }
    models
}

/// 方法与读任务共享的状态。只在锁内做内存操作，从不跨 `await`。
#[derive(Debug)]
struct DriverState {
    translator: Translator,
    capabilities: Capabilities,
    /// 进程已退出（或已关闭）：此后 `send` 返回 `Unavailable`。
    stopped: bool,
    /// 进入「result 已到、interrupt 回执未到」状态的时间点；回执到齐或回合结束时清空。
    unwind_deadline: Option<std::time::Instant>,
    /// 待回执的上限。
    receipt_timeout: Duration,
}

/// 交给泵任务的一项工作。
///
/// 事件不能由驱动直接写 [`EventChannel`]：驱动持有发送端会让事件流永远不出现 EOF。
/// 所有事件（读任务产生的、方法注入的）都经泵任务这一个有序出口。
#[derive(Debug)]
enum WriterItem {
    /// 线性写入 stdin 的一帧。写成功后按序转发 `on_success`，再回执 `ack`。
    Write {
        frame: Value,
        ack: Option<oneshot::Sender<Result<(), String>>>,
        on_success: Vec<AdapterEvent>,
    },
    /// 直接转发的事件（已有序，不需要写入）。
    Event(AdapterEvent),
}

/// 写入结果。
type WriteResult = Result<(), String>;

fn forward(channel: &EventChannel, event: AdapterEvent) {
    channel.send(event);
}

/// 泵任务：唯一的事件出口与 stdin 写者。
///
/// 一旦写入失败就停止写（`writable = false`），此后所有写入请求立即回执失败；但事件仍然
/// 继续转发，直到读任务完成收尾（`done`）并把终止事件入队。这样「写失败 → 终止事件 →
/// EOF」的顺序由单一出口保证。
async fn pump_loop(
    mut stdin: ChildStdin,
    mut rx: mpsc::UnboundedReceiver<WriterItem>,
    channel: EventChannel,
    control: StreamControl,
    mut done: watch::Receiver<bool>,
) {
    let mut writable = true;

    async fn handle(
        item: WriterItem,
        writable: &mut bool,
        stdin: &mut ChildStdin,
        channel: &EventChannel,
        control: &StreamControl,
    ) {
        match item {
            WriterItem::Event(event) => forward(channel, event),
            WriterItem::Write { frame, ack, on_success } => {
                if !*writable {
                    if let Some(ack) = ack {
                        let _ = ack.send(Err("stdin is closed".to_owned()));
                    }
                    return;
                }
                let mut line = match serde_json::to_vec(&frame) {
                    Ok(line) => line,
                    Err(error) => {
                        if let Some(ack) = ack {
                            let _ = ack.send(Err(error.to_string()));
                        }
                        return;
                    }
                };
                line.push(b'\n');
                let written = match stdin.write_all(&line).await {
                    Ok(()) => stdin.flush().await,
                    Err(error) => Err(error),
                };
                match written {
                    Ok(()) => {
                        // 写入成功后才宣布该帧带来的统一事件（例如 PermissionResolved）。
                        for event in on_success {
                            forward(channel, event);
                        }
                        if let Some(ack) = ack {
                            let _ = ack.send(Ok(()));
                        }
                    }
                    Err(error) => {
                        *writable = false;
                        if let Some(ack) = ack {
                            let _ = ack.send(Err(error.to_string()));
                        }
                        // 无论是否有人等待回执，写失败都必须自行收尾：调用方可能已经丢弃
                        // future（例如审批答复入队后 drop），此时没有任何人会把失败升级成
                        // 终止事件。这里直接请求关闭，读任务随后补发 `Error` + `TurnEnd`。
                        control.request_close();
                    }
                }
            }
        }
    }

    loop {
        tokio::select! {
            biased;
            item = rx.recv() => match item {
                Some(item) => handle(item, &mut writable, &mut stdin, &channel, &control).await,
                None => break,
            },
            changed = done.changed() => {
                if changed.is_err() {
                    break;
                }
                // 读任务已收尾：把它在 done 之前入队的终止事件排空，再释放发送端。
                while let Ok(item) = rx.try_recv() {
                    handle(item, &mut writable, &mut stdin, &channel, &control).await;
                }
                break;
            }
        }
    }
}

/// 读任务需要持有的全部句柄（成组传递，避免读任务参数膨胀）。
struct ReaderHandles {
    stdout: BufReader<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    child: Child,
    pgid: u32,
    group: Arc<crate::process::ProcessGroup>,
    shared: Arc<Mutex<DriverState>>,
    control: StreamControl,
    writer: mpsc::UnboundedSender<WriterItem>,
    done: watch::Sender<bool>,
    state_seq: watch::Sender<u64>,
    registry: std::sync::Weak<crate::process::ProcessRegistry>,
    registration_token: u64,
}

/// 读任务：解析每一帧并分发翻译结果，进程结束时补发回合终点。
async fn read_loop(handles: ReaderHandles) -> Result<(), ProviderError> {
    let ReaderHandles {
        stdout,
        stderr,
        mut child,
        pgid,
        group,
        shared,
        control,
        writer,
        done,
        state_seq,
        registry,
        registration_token,
    } = handles;
    let mut lines = stdout.lines();
    // 回执超时：需要状态变化时被唤醒，因此订阅状态序号。
    let mut receipt_changes = state_seq.subscribe();
    let stderr_task = stderr.map(|stderr| {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            // Claude Code 的 stderr 只是诊断输出，事件通道不保存。
            while let Ok(Some(_)) = lines.next_line().await {}
        })
    });

    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    dispatch_line(&line, &shared, &writer);
                    // 唤醒正在等待取消确认的调用方：终态可能刚刚提交。
                    state_seq.send_modify(|seq| *seq += 1);
                }
                // EOF 或读错误：进程不会再有帧。
                Ok(None) | Err(_) => break,
            },
            () = receipt_deadline(&shared, &mut receipt_changes) => {
                let outputs = {
                    let mut state = shared.lock().expect("claude state poisoned");
                    state.unwind_deadline = None;
                    state.translator.on_receipt_timeout()
                };
                enqueue(&writer, outputs);
                state_seq.send_modify(|seq| *seq += 1);
                break;
            }
            () = control.close_requested() => break,
            result = crate::process::leader_exited(pgid) => {
                if result.is_err() { break; }
                // Drain buffered frames, but never let a descendant keep the pipe alive indefinitely.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while let Ok(Ok(Some(line))) = tokio::time::timeout_at(
                    deadline.min(tokio::time::Instant::now() + Duration::from_millis(50)),
                    lines.next_line(),
                ).await {
                    if tokio::time::Instant::now() >= deadline { break; }
                    dispatch_line(&line, &shared, &writer);
                    state_seq.send_modify(|seq| *seq += 1);
                }
                break;
            }
        }
    }

    if let Some(task) = stderr_task {
        task.abort();
    }

    // 收尾：先补发回合终点，再标记停止，最后通知泵任务释放发送端。
    let result = crate::process::terminate(&mut child, pgid, &group).await;
    let exit = result.as_ref().ok().and_then(std::process::ExitStatus::code);
    let outputs = {
        let mut state = shared.lock().expect("claude state poisoned");
        state.stopped = true;
        state.translator.on_eof(exit)
    };
    enqueue(&writer, outputs);
    // 唤醒正在等待取消确认的调用方。
    state_seq.send_modify(|seq| *seq += 1);
    if result.is_ok() {
        let _ = done.send(true);
    }
    if let Some(registry) = registry.upgrade() {
        registry.remove(pgid, registration_token);
    }
    result.map(|_| ())
}

/// 解析一行，交给翻译层，并把产物入队。
fn dispatch_line(line: &str, shared: &Arc<Mutex<DriverState>>, writer: &mpsc::UnboundedSender<WriterItem>) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let raw = match serde_json::from_str::<Value>(line) {
        Ok(raw) => raw,
        Err(_) => {
            // 非 JSON 行（CLI 的诊断输出）：原样保留。
            let _ = writer.send(WriterItem::Event(AdapterEvent::unmapped(
                None,
                PROVIDER_ID,
                serde_json::json!({ "type": "claude_unparsed_line", "line": line }),
            )));
            return;
        }
    };
    let outputs = {
        let mut state = shared.lock().expect("claude state poisoned");
        let outputs = state.translator.on_frame(raw);
        // 进入或离开「result 已到、回执未到」状态时，同步回执超时起点。
        if state.translator.awaiting_receipt() {
            if state.unwind_deadline.is_none() {
                state.unwind_deadline = Some(std::time::Instant::now() + state.receipt_timeout);
            }
        } else {
            state.unwind_deadline = None;
        }
        outputs
    };
    enqueue(writer, outputs);
}

/// 等待「已提交终态、interrupt 回执未到」的截止时间。
///
/// 只有翻译层确实停在 `Unwinding` 时才设置截止时间；其余时候等到状态变化（`state_seq`
/// 在每处理一帧、每次收尾后递增）再重新评估，因此不轮询。
async fn receipt_deadline(shared: &Arc<Mutex<DriverState>>, changes: &mut watch::Receiver<u64>) {
    loop {
        let deadline = {
            let state = shared.lock().expect("claude state poisoned");
            state.unwind_deadline
        };
        match deadline {
            Some(deadline) => {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                return;
            }
            None => {
                if changes.changed().await.is_err() {
                    // 发送端已释放（读任务正在收尾）：永远等待，让 select 的其它分支收尾。
                    std::future::pending::<()>().await;
                }
            }
        }
    }
}

fn enqueue(writer: &mpsc::UnboundedSender<WriterItem>, outputs: Vec<Output>) {
    for output in outputs {
        match output {
            Output::Event(event) => {
                let _ = writer.send(WriterItem::Event(*event));
            }
            Output::Write(frame) => {
                // 翻译层目前不会在帧处理中产生控制帧；若将来产生，按普通写入处理。
                let _ = writer.send(WriterItem::Write {
                    frame,
                    ack: None,
                    on_success: Vec::new(),
                });
            }
        }
    }
}

/// 会话驱动：回合登记、取消确认与终态提交都在同一把锁内完成。
#[derive(Debug)]
struct ClaudeSession {
    group: Arc<crate::process::ProcessGroup>,
    reaped: watch::Receiver<bool>,
    shared: Arc<Mutex<DriverState>>,
    control: StreamControl,
    worker: Mutex<Option<tokio::task::JoinHandle<Result<(), ProviderError>>>>,
    writer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    writer_tx: mpsc::UnboundedSender<WriterItem>,
    /// 状态序号：每次读任务处理完一帧或收尾后递增，用于唤醒取消等待。
    state_seq: watch::Receiver<u64>,
    program: PathBuf,
}

impl ClaudeSession {
    /// 统一收尾：标记会话不可用并请求读任务回收子进程。
    ///
    /// 终止事件（`Error` + `TurnEnd{Failed}`）由读任务的 [`Translator::on_eof`] 发出，
    /// 因此「停止接受请求 → 回收子进程 → 终止事件 → EOF」只有一条路径。
    fn terminate(&self) {
        {
            let mut state = self.shared.lock().expect("claude state poisoned");
            state.stopped = true;
        }
        self.control.request_close();
    }

    /// 把一帧写入请求入队，返回回执通道。调用方必须在持锁时调用，保证与回合登记同序。
    fn enqueue_write(
        &self,
        frame: Value,
        on_success: Vec<AdapterEvent>,
    ) -> Result<oneshot::Receiver<WriteResult>, ProviderError> {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterItem::Write {
                frame,
                ack: Some(tx),
                on_success,
            })
            .map_err(|_| ProviderError::unavailable("claude writer task has exited"))?;
        Ok(rx)
    }

    /// 等待写入回执；失败时走统一收尾。返回的错误描述用于调用方的结构化错误。
    async fn await_write(&self, rx: oneshot::Receiver<WriteResult>) -> Result<(), ProviderError> {
        match tokio::time::timeout(WRITE_ACK_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(detail))) => {
                self.terminate();
                Err(ProviderError::Crashed { detail: Some(detail) })
            }
            Ok(Err(_)) => {
                self.terminate();
                Err(ProviderError::unavailable("claude writer task dropped the write"))
            }
            Err(_) => {
                self.terminate();
                Err(ProviderError::Crashed {
                    detail: Some("stdin write was not acknowledged within timeout".to_owned()),
                })
            }
        }
    }
}

#[async_trait]
impl SessionDriver for ClaudeSession {
    fn capabilities(&self) -> Capabilities {
        self.shared.lock().expect("claude state poisoned").capabilities.clone()
    }

    fn native_session_id(&self) -> Option<NativeSessionId> {
        self.shared
            .lock()
            .expect("claude state poisoned")
            .translator
            .native_session_id()
    }

    async fn send(&self, turn_id: TurnId, input: TurnInput) -> Result<(), ProviderError> {
        if input.model.is_some() || input.effort.is_some() {
            return Err(ProviderError::unavailable(
                "claude turn options require session restart",
            ));
        }
        // 登记与入队在同一临界区：任何 interrupt 帧都不可能插到本回合的用户帧之前。
        let ack = {
            let mut state = self.shared.lock().expect("claude state poisoned");
            if state.stopped {
                return Err(ProviderError::unavailable(format!(
                    "claude process ({}) is no longer running",
                    self.program.display()
                )));
            }
            state.translator.begin_turn(turn_id)?;
            match self.enqueue_write(user_frame(&input.text), Vec::new()) {
                Ok(ack) => ack,
                Err(error) => {
                    state.translator.abort_turn(turn_id);
                    return Err(error);
                }
            }
        };
        // 入队后由事件流负责报告写入错误及终态。
        let _ = self.await_write(ack).await;
        Ok(())
    }

    async fn cancel(&self, turn_id: Option<TurnId>) -> Result<(), ProviderError> {
        // 登记取消与写入 interrupt 在同一个临界区：中断只能指向校验时的那个回合。
        let (target, ack) = {
            let mut state = self.shared.lock().expect("claude state poisoned");
            if state.stopped {
                return Err(ProviderError::CancelNotRegistered {
                    detail: "claude process is no longer running".into(),
                });
            }
            let start = state.translator.begin_cancel(turn_id)?;
            let target = start.turn_id;
            match start.frame {
                Some(frame) => match self.enqueue_write(frame, Vec::new()) {
                    Ok(ack) => (target, Some(ack)),
                    Err(error) => {
                        state.translator.abort_cancel(target);
                        return Err(error);
                    }
                },
                // 同一回合重复取消：中断已在途，只等确认。
                None => (target, None),
            }
        };
        if let Some(ack) = ack {
            self.await_write(ack).await?;
        }

        // 等待该回合的 `result` 提交 `Cancelled`。回执与超时都不算确认。
        let deadline = tokio::time::Instant::now() + CANCEL_CONFIRM_TIMEOUT;
        let mut seq = self.state_seq.clone();
        loop {
            let status = self
                .shared
                .lock()
                .expect("claude state poisoned")
                .translator
                .cancel_status(target);
            match status {
                CancelStatus::Cancelled => return Ok(()),
                CancelStatus::Crashed => {
                    return Err(ProviderError::Crashed {
                        detail: Some("agent process exited before cancellation was confirmed".to_owned()),
                    });
                }
                CancelStatus::Unknown => {
                    // 回合已结束且不是取消（例如自然完成），或者登记已被清理。
                    return Err(ProviderError::TurnNotRunning { turn_id: target });
                }
                CancelStatus::Finished(_) => {
                    // 中断还在途中，回合已经自然结束（完成或普通错误）。终态由实际 result
                    // 决定，`cancel_turn` 不得返回 Ok；`TurnEnd` 事件已按原终态发出。
                    return Err(ProviderError::TurnNotRunning { turn_id: target });
                }
                CancelStatus::Rejected => {
                    // CLI 明确回执 error：中断被拒绝，回合仍在运行。不返回 Ok。
                    return Err(ProviderError::TurnNotRunning { turn_id: target });
                }
                CancelStatus::Pending => {}
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                self.terminate();
                return Err(ProviderError::Crashed {
                    detail: Some("cancellation was not confirmed within timeout".to_owned()),
                });
            }
            match tokio::time::timeout(remaining, seq.changed()).await {
                Ok(Ok(())) => {}
                // 状态通道被丢弃 / 超时：按崩溃收尾。
                Ok(Err(_)) | Err(_) => {
                    self.terminate();
                    return Err(ProviderError::Crashed {
                        detail: Some("cancellation was not confirmed within timeout".to_owned()),
                    });
                }
            }
        }
    }

    async fn respond_permission(
        &self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        // 决议事件作为 `on_success` 附在控制帧上：写入成功才宣布，且与 TurnEnd 同序
        // （TurnEnd 由读任务在此之后入队）。
        let ack = {
            let mut state = self.shared.lock().expect("claude state poisoned");
            if state.stopped {
                return Err(ProviderError::unavailable("claude process is no longer running"));
            }
            let mut frame = None;
            let mut events = Vec::new();
            for output in state.translator.respond(request_id, decision)? {
                match output {
                    Output::Write(item) => frame = Some(item),
                    Output::Event(event) => events.push(*event),
                }
            }
            let frame = frame.ok_or_else(|| ProviderError::internal("permission frame lost"))?;
            self.enqueue_write(frame, events)?
        };
        self.await_write(ack).await
    }

    async fn force_terminate(&self) -> Result<(), ProviderError> {
        self.group.kill()?;
        self.control.request_close();
        let mut reaped = self.reaped.clone();
        reaped
            .wait_for(|done| *done)
            .await
            .map_err(|_| ProviderError::internal("claude reader stopped before reaping"))?;
        Ok(())
    }

    async fn close(&self) -> Result<(), ProviderError> {
        self.control.request_close();
        let worker = self.worker.lock().expect("claude worker poisoned").take();
        let worker_result = if let Some(worker) = worker {
            worker
                .await
                .map_err(|error| ProviderError::internal(format!("claude reader failed: {error}")))?
        } else {
            Ok(())
        };
        let writer = self.writer.lock().expect("claude writer poisoned").take();
        if let Some(writer) = writer {
            let _ = writer.await;
        }
        worker_result
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        // 只请求关闭：读任务先补发终止事件，泵任务排空后释放发送端，消费者随后读到 EOF。
        self.control.request_close();
    }
}

#[cfg(test)]
mod permission_mode_tests {
    use super::*;

    #[test]
    fn fable_long_context_without_standard_gets_standard_fallback() {
        let models = parse_claude_models(&serde_json::json!([
            {"value":"fable", "resolvedModel":"claude-fable-5-2", "displayName":"Fable 5.2 [1m]"}
        ]));
        assert_eq!(
            models.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(),
            ["claude-fable-5-2", "claude-fable-5-2[1m]"]
        );
        let both = parse_claude_models(&serde_json::json!([
            {"value":"fable", "resolvedModel":"claude-fable-5-2", "displayName":"Fable"},
            {"value":"fable[1m]", "resolvedModel":"claude-fable-5-2", "displayName":"Fable [1m]"}
        ]));
        assert_eq!(both.len(), 2);
    }

    #[test]
    fn parse_models_resolves_aliases_and_preserves_long_context() {
        let data = serde_json::json!([
            {"value":"default", "resolvedModel":"claude-opus-5-5"},
            {"value":"opus", "resolvedModel":"claude-opus-5-5", "displayName":"Opus", "supportedEffortLevels":["high"]},
            {"value":"opus[1m]", "resolvedModel":"claude-opus-5-5", "displayName":"Opus [1m]"},
            {"value":"unknown-alias", "displayName":"Unknown"}
        ]);
        let models = parse_claude_models(&data);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "claude-opus-5-5");
        assert_eq!(models[0].display_name.as_deref(), Some("Opus 5.5"));
        assert_eq!(models[0].efforts, ["high"]);
        assert_eq!(models[1].id, "claude-opus-5-5[1m]");
        assert!(models[1].display_name.as_deref().unwrap().contains("[1m]"));
        assert!(models.iter().all(|model| !model.is_default));
    }

    #[tokio::test]
    async fn discovery_is_cached_and_failure_uses_concrete_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("calls");
        let script = format!(
            r#"import json, pathlib, sys
p = pathlib.Path({:?})
p.write_text(p.read_text() + 'x' if p.exists() else 'x')
req = json.loads(sys.stdin.readline())
print(json.dumps({{'type':'control_response','response':{{'request_id':req['request_id'],'response':{{'models':[{{'value':'opus','resolvedModel':'claude-opus-5-5','displayName':'Opus'}}]}}}}}}))"#,
            count.to_str().unwrap()
        );
        let adapter = ClaudeAdapter::with_program("python3").with_args(["-c", &script]);
        let cloned = adapter.clone();
        let (first, second) = tokio::join!(adapter.models(), cloned.models());
        assert_eq!(first, second);
        assert_eq!(first[0].id, "claude-opus-5-5");
        assert_eq!(std::fs::read_to_string(count).unwrap(), "x");
        let missing = ClaudeAdapter::with_program(dir.path().join("not-present"));
        assert_eq!(missing.models().await.len(), 4);
        assert_eq!(missing.models().await[3].id, "claude-haiku-5-5");
    }

    #[test]
    fn command_passes_concrete_model_id() {
        let adapter = ClaudeAdapter::new();
        let mut ctx = SessionContext::new(".");
        ctx.model = Some("claude-opus-5-5".into());
        let command = adapter.command(&ctx);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--model" && pair[1] == "claude-opus-5-5")
        );
    }

    #[test]
    fn command_passes_explicit_permission_mode() {
        let adapter = ClaudeAdapter::new();
        let mut ctx = SessionContext::new(".");
        let command = adapter.command(&ctx);
        assert!(!command.as_std().get_args().any(|arg| arg == "--permission-mode"));
        ctx.permission_mode = Some("default".into());
        let command = adapter.command(&ctx);
        assert!(!command.as_std().get_args().any(|arg| arg == "--permission-mode"));
        ctx.permission_mode = Some("plan".into());
        let command = adapter.command(&ctx);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--permission-mode" && pair[1] == "plan")
        );
    }
}
